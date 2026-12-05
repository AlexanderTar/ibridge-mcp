// SPDX-License-Identifier: Apache-2.0

//! What `ibridge serve --hosted` needs to know, and the checks that stop it starting without it.

use std::net::SocketAddr;
use std::path::PathBuf;

use ibridge_core::AppleId;
use url::Url;

use crate::billing::BillingConfig;
use crate::identity::IdentityConfig;
use crate::limits::Guards;
use crate::oauth::{Access, ConfigError, OAuthConfig};

/// The environment variable listing the addresses that may sign in (self-host).
pub const ALLOWED_APPLE_IDS: &str = "IBRIDGE_ALLOWED_APPLE_IDS";

/// The environment variable that closes or opens sign-ups: `closed` or `open` (the default).
pub const SIGNUPS: &str = "IBRIDGE_SIGNUPS";
/// The environment variable holding the contact address the privacy policy and terms show.
pub const CONTACT: &str = "IBRIDGE_CONTACT";
/// The environment variable holding the Muse connector verification token, a hex string.
pub const MUSE_CHALLENGE: &str = "IBRIDGE_MUSE_CHALLENGE";
/// The environment variable holding the product home page a browser opening `/mcp` is sent to.
pub const HOME_URL: &str = "IBRIDGE_HOME_URL";
/// The environment variable that sets how many accounts an open service holds.
pub const SIGNUP_CAP: &str = "IBRIDGE_SIGNUP_CAP";

/// The environment variable that says a trusted proxy fronts the server: `true` or `false` (the default).
pub const BEHIND_PROXY: &str = "IBRIDGE_BEHIND_PROXY";

/// Accounts an open service holds unless `IBRIDGE_SIGNUP_CAP` says otherwise.
const DEFAULT_SIGNUP_CAP: usize = 50;

/// The command-line half of the configuration.
#[derive(Debug, Clone)]
pub struct HostedOptions {
    /// Where to listen.
    pub addr: SocketAddr,
    /// The origin clients reach, such as `https://mcp.ibridge.fyi`.
    pub public_url: String,
    /// Where the database and its backups live.
    pub data_dir: PathBuf,
    /// Run the public service, open to any iCloud account.
    pub multi_tenant: bool,
    /// A proxy that appends the client address to `X-Forwarded-For` fronts the server.
    pub behind_proxy: bool,
}

/// A hosted configuration that is safe to start with.
#[derive(Debug, Clone)]
pub struct HostedConfig {
    /// Where to listen.
    pub addr: SocketAddr,
    /// Where the database and its backups live.
    pub data_dir: PathBuf,
    /// The OAuth settings, including who may sign in.
    pub oauth: OAuthConfig,
    /// Accounts the service may hold, when it is open to anyone.
    pub signup_cap: Option<usize>,
    /// Call, size and time limits.
    pub guards: Guards,
    /// Sign in with Apple and Firebase, when their settings are present.
    pub identity: Option<IdentityConfig>,
    /// Stripe plans, when their settings are present.
    pub billing: Option<BillingConfig>,
}

/// Why the hosted server refuses to start.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StartError {
    /// Neither an allowlist nor `--multi-tenant`: the server would not know who may sign in.
    #[error("hosted mode needs {ALLOWED_APPLE_IDS} (self-host) or --multi-tenant (public service)")]
    NoAccessPolicy,
    /// An entry in the allowlist is not an iCloud address.
    #[error("an entry in {ALLOWED_APPLE_IDS} is not an iCloud address")]
    BadAllowList,
    /// `IBRIDGE_SIGNUPS=closed` with nobody on the allowlist: nobody could ever sign in.
    #[error("closed sign-ups need {ALLOWED_APPLE_IDS} to say who may sign in")]
    ClosedWithoutAllowlist,
    /// `IBRIDGE_SIGNUPS` is neither `open` nor `closed`.
    #[error("{SIGNUPS} must be open or closed")]
    BadSignups,
    /// `IBRIDGE_SIGNUP_CAP` is not a whole number of at least 1.
    #[error("{SIGNUP_CAP} must be a whole number of at least 1")]
    BadSignupCap,
    /// `IBRIDGE_BEHIND_PROXY` is neither `true` nor `false`.
    #[error("{BEHIND_PROXY} must be true or false")]
    BadBehindProxy,
    /// `IBRIDGE_CONTACT` is longer than 200 characters or holds a control character.
    #[error("{CONTACT} must be one line of at most 200 characters")]
    BadContact,
    /// `IBRIDGE_MUSE_CHALLENGE` is not 16 to 128 lowercase hex characters.
    #[error("{MUSE_CHALLENGE} must be 16 to 128 lowercase hex characters")]
    BadMuseChallenge,
    /// `IBRIDGE_HOME_URL` is not an https origin.
    #[error("{HOME_URL} must be an https origin such as https://ibridge.fyi")]
    BadHomeUrl,
    /// The public URL cannot be an OAuth issuer.
    #[error(transparent)]
    PublicUrl(#[from] ConfigError),
    /// The Sign in with Apple and Firebase settings are incomplete or unusable.
    #[error(transparent)]
    Identity(ConfigError),
    /// The Stripe settings are incomplete or unusable.
    #[error(transparent)]
    Billing(ConfigError),
    /// Stripe billing is set but Sign in with Apple is not: a plan needs a user to belong to.
    #[error("Stripe billing needs the Apple and Firebase sign-in settings too")]
    BillingNeedsIdentity,
    /// Stripe billing is set but `IBRIDGE_CONTACT` is not: the terms must name a contact.
    #[error("Stripe billing needs {CONTACT}, the address the subscription terms give")]
    BillingNeedsContact,
}

impl HostedConfig {
    /// Checks `options` and the environment `env` reads from.
    ///
    /// # Errors
    ///
    /// Returns [`StartError`] when nobody is said to be allowed to sign in, or a
    /// value is malformed. Nothing is created or opened before these checks pass.
    pub fn resolve(
        options: HostedOptions,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, StartError> {
        let HostedOptions {
            addr,
            public_url,
            data_dir,
            multi_tenant,
            behind_proxy,
        } = options;
        let listed = allowed_apple_ids(env(ALLOWED_APPLE_IDS).as_deref().unwrap_or_default())?;
        let closed = match env(SIGNUPS).as_deref() {
            None | Some("open") => false,
            Some("closed") => true,
            Some(_) => return Err(StartError::BadSignups),
        };
        // An allowlist always restricts sign-in, even next to --multi-tenant, and it
        // bounds the accounts by itself.
        let (access, signup_cap) = if !listed.is_empty() {
            (Access::AllowList(listed), None)
        } else if closed {
            return Err(StartError::ClosedWithoutAllowlist);
        } else if multi_tenant {
            (Access::MultiTenant, Some(signup_cap(env(SIGNUP_CAP))?))
        } else {
            return Err(StartError::NoAccessPolicy);
        };
        let mut oauth = OAuthConfig::new(&public_url, access)?;
        if behind_proxy || behind_proxy_env(env(BEHIND_PROXY).as_deref())? {
            oauth = oauth.behind_proxy();
        }
        if let Some(contact) = env(CONTACT)
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
        {
            if contact.chars().count() > 200 || contact.chars().any(char::is_control) {
                return Err(StartError::BadContact);
            }
            oauth = oauth.contact(contact);
        }
        if let Some(token) = env(MUSE_CHALLENGE)
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
        {
            oauth = oauth.muse_challenge(muse_challenge(token)?);
        }
        if let Some(home) = env(HOME_URL)
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
        {
            oauth = oauth.home_url(home_url(&home)?);
        }
        let identity = IdentityConfig::from_env(&env).map_err(StartError::Identity)?;
        let billing = BillingConfig::from_env(&env).map_err(StartError::Billing)?;
        if billing.is_some() {
            if identity.is_none() {
                return Err(StartError::BillingNeedsIdentity);
            }
            if oauth.contact_address().is_none() {
                return Err(StartError::BillingNeedsContact);
            }
        }
        Ok(Self {
            addr,
            data_dir,
            oauth,
            signup_cap,
            guards: Guards::default(),
            identity,
            billing,
        })
    }
}

/// Whether `IBRIDGE_BEHIND_PROXY` turns proxy trust on. Unset means off.
fn behind_proxy_env(value: Option<&str>) -> Result<bool, StartError> {
    match value.map(str::trim) {
        None | Some("" | "false" | "0") => Ok(false),
        Some("true" | "1") => Ok(true),
        Some(_) => Err(StartError::BadBehindProxy),
    }
}

/// The product home page: an https origin with no path, query, fragment or user info,
/// so a redirect to it can carry nothing from the request.
fn home_url(value: &str) -> Result<Url, StartError> {
    let url = Url::parse(value).map_err(|_| StartError::BadHomeUrl)?;
    let origin_only = url.scheme() == "https"
        && matches!(url.path(), "" | "/")
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none();
    if origin_only {
        Ok(url)
    } else {
        Err(StartError::BadHomeUrl)
    }
}

/// A Muse challenge token: 16 to 128 lowercase hex characters, so it is safe in a path and a body.
fn muse_challenge(token: String) -> Result<String, StartError> {
    let hex = token
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if hex && (16..=128).contains(&token.len()) {
        Ok(token)
    } else {
        Err(StartError::BadMuseChallenge)
    }
}

/// The account cap: `value` when the operator set one, else the default.
fn signup_cap(value: Option<String>) -> Result<usize, StartError> {
    match value {
        None => Ok(DEFAULT_SIGNUP_CAP),
        Some(text) => text
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|cap| *cap >= 1)
            .ok_or(StartError::BadSignupCap),
    }
}

/// Reads a comma-separated list of addresses. Blank entries are skipped.
fn allowed_apple_ids(list: &str) -> Result<Vec<AppleId>, StartError> {
    list.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| AppleId::try_from(entry).map_err(|_| StartError::BadAllowList))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{
        ALLOWED_APPLE_IDS, BEHIND_PROXY, CONTACT, HOME_URL, HostedConfig, HostedOptions, StartError,
    };
    use crate::billing::{
        STRIPE_PRICE_MONTHLY, STRIPE_PRICE_YEARLY, STRIPE_SECRET_KEY, STRIPE_WEBHOOK_SECRET,
    };
    use crate::identity::{
        APPLE_KEY_ID, APPLE_PRIVATE_KEY, APPLE_SERVICES_ID, APPLE_TEAM_ID, FIREBASE_API_KEY,
        FIREBASE_PROJECT_ID,
    };
    use crate::oauth::ConfigError;

    #[derive(Clone, Copy)]
    enum Mode {
        SelfHost,
        Public,
    }

    fn options(mode: Mode) -> HostedOptions {
        HostedOptions {
            addr: "0.0.0.0:8080".parse().expect("address"),
            public_url: "https://ibridge.example".to_owned(),
            data_dir: "/data".into(),
            multi_tenant: matches!(mode, Mode::Public),
            behind_proxy: false,
        }
    }

    fn resolve(mode: Mode, vars: &[(&str, &str)]) -> Result<HostedConfig, StartError> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        HostedConfig::resolve(options(mode), |name| vars.get(name).cloned())
    }

    #[test]
    fn hosted_refuses_start_without_allowlist_or_multi_tenant() {
        for vars in [
            vec![],
            vec![(ALLOWED_APPLE_IDS, "")],
            vec![(ALLOWED_APPLE_IDS, " , ")],
        ] {
            let error = resolve(Mode::SelfHost, &vars).expect_err("no policy, no start");
            assert!(
                matches!(error, StartError::NoAccessPolicy),
                "{vars:?}: {error}"
            );
            let text = error.to_string();
            assert!(
                text.contains(ALLOWED_APPLE_IDS) && text.contains("--multi-tenant"),
                "the message names both ways forward: {text}"
            );
        }
    }

    use super::{SIGNUP_CAP as CAP, SIGNUPS};

    #[test]
    fn contact_comes_from_the_environment() {
        let config =
            resolve(Mode::Public, &[(CONTACT, "  privacy@ibridge.example ")]).expect("resolves");
        assert_eq!(
            config.oauth.contact_address(),
            Some("privacy@ibridge.example"),
            "trimmed"
        );
        for blank in [vec![], vec![(CONTACT, "   ")]] {
            let config = resolve(Mode::Public, &blank).expect("resolves");
            assert_eq!(
                config.oauth.contact_address(),
                None,
                "{blank:?}: no address is invented"
            );
        }
        let too_long = "a".repeat(201);
        for bad in [too_long.as_str(), "line one\nline two"] {
            let error = resolve(Mode::Public, &[(CONTACT, bad)]).expect_err("refused");
            assert!(matches!(error, StartError::BadContact), "{bad:?}: {error}");
        }
    }

    #[test]
    fn muse_challenge_comes_from_the_environment() {
        use super::MUSE_CHALLENGE;
        let token = "6d05564ec11a6322146485e187f3ffe161c66d6560980345fa8c04bc92714be2";
        let padded = format!(" {token}\n");
        let config = resolve(Mode::Public, &[(MUSE_CHALLENGE, &padded)]).expect("resolves");
        assert_eq!(config.oauth.muse_challenge_token(), Some(token), "trimmed");
        for blank in [vec![], vec![(MUSE_CHALLENGE, "  ")]] {
            let config = resolve(Mode::Public, &blank).expect("resolves");
            assert_eq!(config.oauth.muse_challenge_token(), None, "{blank:?}: off");
        }
        let too_long = "a".repeat(129);
        for bad in [
            "abc123",
            "6D05564EC11A6322",
            "6d05564e/c11a6322",
            "../../../etc/pass",
            too_long.as_str(),
        ] {
            let error = resolve(Mode::Public, &[(MUSE_CHALLENGE, bad)]).expect_err("refused");
            assert!(
                matches!(error, StartError::BadMuseChallenge),
                "{bad:?}: {error}"
            );
        }
    }

    #[test]
    fn home_url_comes_from_the_environment() {
        for vars in [vec![], vec![(HOME_URL, "   ")]] {
            let config = resolve(Mode::Public, &vars).expect("resolves");
            assert_eq!(
                config.oauth.home_url_str(),
                None,
                "{vars:?}: no page is invented"
            );
        }
        let config =
            resolve(Mode::Public, &[(HOME_URL, " https://ibridge.fyi/ ")]).expect("resolves");
        assert_eq!(
            config.oauth.home_url_str(),
            Some("https://ibridge.fyi"),
            "trimmed to the origin"
        );
        for bad in [
            "http://ibridge.fyi",
            "http://127.0.0.1/",
            "https://ibridge.fyi/mcp",
            "https://ibridge.fyi?next=/mcp",
            "not a url",
        ] {
            let error = resolve(Mode::Public, &[(HOME_URL, bad)]).expect_err("refused");
            assert!(matches!(error, StartError::BadHomeUrl), "{bad:?}: {error}");
        }
        let error =
            resolve(Mode::Public, &[(HOME_URL, "http://evil.example")]).expect_err("refused");
        assert!(
            !error.to_string().contains("evil.example"),
            "the message does not echo the value"
        );
    }

    #[test]
    fn signups_closed_allows_only_allowlist() {
        let ada = ibridge_core::AppleId::try_from("ada@icloud.com").expect("apple id");
        let eve = ibridge_core::AppleId::try_from("eve@icloud.com").expect("apple id");
        for mode in [Mode::SelfHost, Mode::Public] {
            let closed = resolve(
                mode,
                &[(SIGNUPS, "closed"), (ALLOWED_APPLE_IDS, "ada@icloud.com")],
            )
            .expect("closed with an allowlist starts");
            assert!(
                closed.oauth.may_sign_in(&ada),
                "the listed address signs in"
            );
            assert!(
                !closed.oauth.may_sign_in(&eve),
                "nobody else does, even when public"
            );
            assert_eq!(closed.signup_cap, None, "the list already bounds accounts");

            let error =
                resolve(mode, &[(SIGNUPS, "closed")]).expect_err("closed with nobody listed");
            assert!(
                matches!(error, StartError::ClosedWithoutAllowlist),
                "{error}"
            );
        }
        let error = resolve(Mode::Public, &[(SIGNUPS, "sometimes")]).expect_err("unknown mode");
        assert!(matches!(error, StartError::BadSignups), "{error}");
    }

    #[test]
    fn open_signups_are_capped_at_50_unless_told_otherwise() {
        let open = resolve(Mode::Public, &[]).expect("starts");
        assert_eq!(open.signup_cap, Some(50), "the default cap");
        let spelled = resolve(Mode::Public, &[(SIGNUPS, "open")]).expect("starts");
        assert_eq!(spelled.signup_cap, Some(50), "open is the default");
        let raised = resolve(Mode::Public, &[(CAP, "75")]).expect("starts");
        assert_eq!(raised.signup_cap, Some(75), "the operator may raise it");
        for bad in ["0", "many", "-1", ""] {
            let error = resolve(Mode::Public, &[(CAP, bad)]).expect_err("bad cap");
            assert!(
                matches!(error, StartError::BadSignupCap),
                "{bad:?}: {error}"
            );
        }
    }

    #[test]
    fn an_allowlist_or_multi_tenant_lets_it_start() {
        let listed = resolve(
            Mode::SelfHost,
            &[(ALLOWED_APPLE_IDS, "ada@icloud.com, Bob@me.com")],
        )
        .expect("an allowlist starts it");
        let ada = ibridge_core::AppleId::try_from("ada@icloud.com").expect("apple id");
        let eve = ibridge_core::AppleId::try_from("eve@icloud.com").expect("apple id");
        assert!(listed.oauth.may_sign_in(&ada), "listed");
        assert!(
            listed
                .oauth
                .may_sign_in(&ibridge_core::AppleId::try_from("bob@me.com").expect("apple id")),
            "case does not matter"
        );
        assert!(!listed.oauth.may_sign_in(&eve), "not listed");

        let open = resolve(Mode::Public, &[]).expect("multi-tenant starts it");
        assert!(open.oauth.may_sign_in(&eve), "anyone may sign in");
    }

    #[test]
    fn a_bad_allowlist_entry_or_public_url_refuses() {
        let error = resolve(
            Mode::SelfHost,
            &[(ALLOWED_APPLE_IDS, "ada@icloud.com, not-an-address")],
        )
        .expect_err("bad entry");
        assert!(matches!(error, StartError::BadAllowList), "{error}");
        assert!(
            !error.to_string().contains("not-an-address"),
            "the message does not echo the entry"
        );

        let mut bad = options(Mode::Public);
        bad.public_url = "http://ibridge.example".to_owned();
        let error = HostedConfig::resolve(bad, |_| None).expect_err("http is not an issuer");
        assert!(matches!(error, StartError::PublicUrl(_)), "{error}");
    }

    #[test]
    fn behind_proxy_env_reaches_peer() {
        for on in ["true", " true ", "1"] {
            let config = resolve(Mode::Public, &[(BEHIND_PROXY, on)]).expect("resolves");
            assert!(config.oauth.is_behind_proxy(), "{on:?} trusts the proxy");
        }
        for off in ["false", "0", ""] {
            let config = resolve(Mode::Public, &[(BEHIND_PROXY, off)]).expect("resolves");
            assert!(!config.oauth.is_behind_proxy(), "{off:?} does not");
        }
        let mut flagged = options(Mode::Public);
        flagged.behind_proxy = true;
        let config = HostedConfig::resolve(flagged, |_| None).expect("resolves");
        assert!(config.oauth.is_behind_proxy(), "--behind-proxy trusts it");
        for bad in ["yes", "on", "2"] {
            let error = resolve(Mode::Public, &[(BEHIND_PROXY, bad)]).expect_err("refused");
            assert!(
                matches!(error, StartError::BadBehindProxy),
                "{bad:?}: {error}"
            );
        }
    }

    #[test]
    fn behind_proxy_off_by_default() {
        let config = resolve(Mode::Public, &[]).expect("resolves");
        assert!(
            !config.oauth.is_behind_proxy(),
            "nobody opts in by accident"
        );
    }

    #[test]
    fn absent_identity_settings_leave_hosted_mode_unchanged() {
        let config = resolve(Mode::Public, &[]).expect("starts");
        assert!(config.identity.is_none(), "no settings, no Apple sign-in");
    }

    #[test]
    fn partial_identity_settings_fail_startup_naming_the_missing_ones() {
        let error = resolve(
            Mode::Public,
            &[
                (APPLE_SERVICES_ID, "fyi.ibridge.signin"),
                (FIREBASE_API_KEY, "secret-value"),
            ],
        )
        .expect_err("a partial group does not start");
        let StartError::Identity(ConfigError::IdentityIncomplete { missing }) = &error else {
            panic!("expected an incomplete identity group, got {error:?}");
        };
        assert!(missing.contains(&APPLE_TEAM_ID), "{missing:?}");
        let text = error.to_string();
        assert!(
            text.contains(APPLE_TEAM_ID) && !text.contains("secret-value"),
            "{text}"
        );
    }

    #[test]
    fn a_full_identity_group_is_carried_into_the_config() {
        let pem = crate::identity::jwt::test_key::es256_pem();
        let config = resolve(
            Mode::Public,
            &[
                (APPLE_SERVICES_ID, "fyi.ibridge.signin"),
                (APPLE_TEAM_ID, "TEAM123456"),
                (APPLE_KEY_ID, "KEY1234567"),
                (APPLE_PRIVATE_KEY, pem.as_str()),
                (FIREBASE_PROJECT_ID, "ibridge-fyi"),
                (FIREBASE_API_KEY, "key"),
            ],
        )
        .expect("starts");
        let identity = config.identity.expect("identity is on");
        assert_eq!(identity.firebase_project_id, "ibridge-fyi");
    }

    fn identity_vars(pem: &str) -> Vec<(&'static str, String)> {
        vec![
            (APPLE_SERVICES_ID, "fyi.ibridge.signin".to_owned()),
            (APPLE_TEAM_ID, "TEAM123456".to_owned()),
            (APPLE_KEY_ID, "KEY1234567".to_owned()),
            (APPLE_PRIVATE_KEY, pem.to_owned()),
            (FIREBASE_PROJECT_ID, "ibridge-fyi".to_owned()),
            (FIREBASE_API_KEY, "key".to_owned()),
        ]
    }

    fn stripe_vars() -> Vec<(&'static str, String)> {
        vec![
            (STRIPE_SECRET_KEY, "sk_test_x".to_owned()),
            (STRIPE_WEBHOOK_SECRET, "whsec_x".to_owned()),
            (STRIPE_PRICE_MONTHLY, "price_month".to_owned()),
            (STRIPE_PRICE_YEARLY, "price_year".to_owned()),
        ]
    }

    fn resolve_owned(vars: Vec<(&'static str, String)>) -> Result<HostedConfig, StartError> {
        let vars: HashMap<String, String> = vars
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect();
        HostedConfig::resolve(options(Mode::Public), |name| vars.get(name).cloned())
    }

    #[test]
    fn absent_billing_settings_leave_hosted_mode_unchanged() {
        let config = resolve(Mode::Public, &[]).expect("starts");
        assert!(config.billing.is_none(), "no settings, nobody is gated");
    }

    #[test]
    fn billing_partial_settings_fail_startup_naming_the_missing_ones() {
        let mut vars = identity_vars(&crate::identity::jwt::test_key::es256_pem());
        vars.push((CONTACT, "privacy@ibridge.example".to_owned()));
        vars.push((STRIPE_SECRET_KEY, "sk_test_secret-value".to_owned()));
        let error = resolve_owned(vars).expect_err("a partial group does not start");
        let StartError::Billing(ConfigError::BillingIncomplete { missing }) = &error else {
            panic!("expected an incomplete billing group, got {error:?}");
        };
        assert!(missing.contains(&STRIPE_WEBHOOK_SECRET), "{missing:?}");
        assert!(!error.to_string().contains("secret-value"), "{error}");
    }

    #[test]
    fn billing_without_identity_is_error() {
        let mut vars = stripe_vars();
        vars.push((CONTACT, "privacy@ibridge.example".to_owned()));
        let error = resolve_owned(vars).expect_err("billing needs identity");
        assert!(
            matches!(error, StartError::BillingNeedsIdentity),
            "{error:?}"
        );
        assert!(error.to_string().contains("Apple"), "{error}");
    }

    #[test]
    fn billing_without_contact_is_error() {
        let mut vars = identity_vars(&crate::identity::jwt::test_key::es256_pem());
        vars.extend(stripe_vars());
        let error = resolve_owned(vars.clone()).expect_err("billing needs a contact");
        assert!(
            matches!(error, StartError::BillingNeedsContact),
            "{error:?}"
        );
        assert!(error.to_string().contains(CONTACT), "{error}");
        vars.push((CONTACT, "   ".to_owned()));
        let error = resolve_owned(vars).expect_err("a blank contact is none");
        assert!(
            matches!(error, StartError::BillingNeedsContact),
            "{error:?}"
        );
    }

    #[test]
    fn billing_with_identity_and_contact_is_carried_into_the_config() {
        let mut vars = identity_vars(&crate::identity::jwt::test_key::es256_pem());
        vars.extend(stripe_vars());
        vars.push((CONTACT, "privacy@ibridge.example".to_owned()));
        let config = resolve_owned(vars).expect("starts");
        let billing = config.billing.expect("billing is on");
        assert_eq!(billing.price_monthly, "price_month");
        assert!(config.identity.is_some());
    }
}
