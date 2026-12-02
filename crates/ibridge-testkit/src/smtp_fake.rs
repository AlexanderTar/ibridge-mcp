// SPDX-License-Identifier: Apache-2.0

//! An SMTP server on loopback that offers STARTTLS, with a throwaway certificate authority.
//!
//! It records every command line a client sends, before and after the TLS upgrade, so a test
//! can check what a client did and did not send (for example, no `AUTH`).

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

use crate::tls_fake::tls_acceptor;

/// How the fake treats a client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SmtpScript {
    /// Greets, offers STARTTLS, upgrades, answers `EHLO` (offering `AUTH`) and `QUIT`.
    StartTls,
    /// Greets and answers `EHLO` but does not offer STARTTLS.
    NoStartTls,
    /// Accepts the connection and never says a word.
    Silent,
    /// Offers STARTTLS and agrees to it, then resets the connection instead of shaking hands.
    ResetAfterStartTls,
}

/// A STARTTLS SMTP server on `127.0.0.1`.
#[derive(Debug)]
pub struct SmtpStartTlsFake {
    addr: SocketAddr,
    root: Vec<u8>,
    commands: Arc<Mutex<Vec<String>>>,
}

impl SmtpStartTlsFake {
    /// Starts a server whose certificate is valid for `host` only.
    ///
    /// # Panics
    ///
    /// Panics when the certificate cannot be made or the port cannot be bound.
    pub async fn start(host: &str, script: SmtpScript) -> Self {
        let (acceptor, root) = tls_acceptor(host);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let commands = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&commands);
        tokio::spawn(async move {
            while let Ok((stream, _peer)) = listener.accept().await {
                let (acceptor, log) = (acceptor.clone(), Arc::clone(&log));
                tokio::spawn(async move {
                    let _ = serve(stream, &acceptor, &log, script).await;
                });
            }
        });
        Self {
            addr,
            root,
            commands,
        }
    }

    /// The port the fake listens on.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// The DER bytes of the certificate authority a client must trust.
    #[must_use]
    pub fn root_der(&self) -> Vec<u8> {
        self.root.clone()
    }

    /// Every command line received so far, in order, without the line ending.
    #[must_use]
    pub fn commands(&self) -> Vec<String> {
        self.commands
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

async fn serve(
    stream: TcpStream,
    acceptor: &TlsAcceptor,
    log: &Mutex<Vec<String>>,
    script: SmtpScript,
) -> std::io::Result<()> {
    if script == SmtpScript::Silent {
        return std::future::pending().await;
    }
    let mut plain = BufReader::new(stream);
    plain
        .get_mut()
        .write_all(b"220 localhost ESMTP\r\n")
        .await?;
    let offered = if matches!(
        script,
        SmtpScript::StartTls | SmtpScript::ResetAfterStartTls
    ) {
        "250-localhost\r\n250-STARTTLS\r\n250 8BITMIME\r\n"
    } else {
        "250-localhost\r\n250 8BITMIME\r\n"
    };
    if !commands(&mut plain, log, offered, Until::StartTls).await? {
        return Ok(());
    }
    if script == SmtpScript::ResetAfterStartTls {
        // Zero linger turns the close into a reset, which is what a middlebox that kills
        // the handshake sends.
        #[expect(
            deprecated,
            reason = "a zero linger is how a test makes the close a reset"
        )]
        let reset = plain
            .into_inner()
            .set_linger(Some(std::time::Duration::ZERO));
        reset?;
        return Ok(());
    }
    let tls = acceptor.accept(plain.into_inner()).await?;
    let mut tls = BufReader::new(tls);
    commands(
        &mut tls,
        log,
        "250-localhost\r\n250-AUTH PLAIN LOGIN\r\n250 8BITMIME\r\n",
        Until::Quit,
    )
    .await?;
    Ok(())
}

/// What ends a command loop besides `QUIT`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Until {
    /// The client asks to upgrade with `STARTTLS`.
    StartTls,
    /// Only `QUIT` or a closed connection.
    Quit,
}

/// Answers command lines until `QUIT`, or until `STARTTLS` when `until` says so. Returns
/// whether the client asked to upgrade.
async fn commands<S: AsyncRead + AsyncWrite + Unpin>(
    reader: &mut BufReader<S>,
    log: &Mutex<Vec<String>>,
    ehlo_reply: &str,
    until: Until,
) -> std::io::Result<bool> {
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(false);
        }
        let line = line.trim_end().to_owned();
        log.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(line.clone());
        let verb = line.split_whitespace().next().unwrap_or_default();
        let reply: &str = match verb.to_ascii_uppercase().as_str() {
            "EHLO" | "HELO" => ehlo_reply,
            "STARTTLS" if until == Until::StartTls => {
                reader
                    .get_mut()
                    .write_all(b"220 ready to start TLS\r\n")
                    .await?;
                return Ok(true);
            }
            "QUIT" => {
                reader.get_mut().write_all(b"221 bye\r\n").await?;
                return Ok(false);
            }
            _ => "502 not implemented\r\n",
        };
        reader.get_mut().write_all(reply.as_bytes()).await?;
    }
}
