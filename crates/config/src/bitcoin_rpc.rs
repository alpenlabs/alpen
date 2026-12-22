//! Outbound Bitcoin RPC settings shared by the node and datatool.

use std::env;

#[cfg(feature = "btc-client")]
use bitcoind_async_client::{error::ClientError, Auth};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::SecretString;

/// Carries one layer of Bitcoin RPC settings. An empty layer changes nothing.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BitcoinRpcSettings {
    /// Endpoint including any provider-specific path.
    pub rpc_url: Option<SecretString>,
    /// Explicit mode, inferred from credentials when absent.
    pub rpc_auth: Option<String>,
    /// HTTP Basic username.
    pub rpc_user: Option<SecretString>,
    /// HTTP Basic password.
    pub rpc_password: Option<SecretString>,
    /// HTTP Bearer token without the scheme.
    pub rpc_bearer_token: Option<SecretString>,
}

/// Describes an invalid outbound Bitcoin RPC configuration without including its values.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum BitcoinRpcError {
    /// An environment variable is not valid Unicode.
    #[error("{0} must be valid Unicode")]
    InvalidEnvironment(&'static str),
    /// The endpoint is absent or empty.
    #[error("set a non-empty Bitcoin rpc_url (BITCOIND_RPC_URL)")]
    MissingUrl,
    /// The requested mode is unsupported.
    #[error("Bitcoin rpc_auth must be basic, bearer or none")]
    InvalidMode,
    /// Explicit settings request incompatible authentication schemes.
    #[error("conflicting Bitcoin RPC settings: choose only rpc_user and rpc_password, rpc_bearer_token, or rpc_auth=none")]
    Conflict,
    /// Basic credentials must be supplied as a pair.
    #[error("Bitcoin Basic auth requires both a non-empty rpc_user and rpc_password")]
    Basic,
    /// The token must be usable in an HTTP header.
    #[error("Bitcoin Bearer auth requires a non-empty rpc_bearer_token of visible ASCII characters without spaces")]
    Bearer,
}

/// Selects exactly one outbound authorization scheme.
#[derive(Debug, PartialEq, Eq)]
pub enum BitcoinRpcAuth<'a> {
    /// Omits the Authorization header.
    None,
    /// Uses HTTP Basic with the supplied username and password.
    Basic(&'a SecretString, &'a SecretString),
    /// Sends one Bearer header.
    Bearer(&'a SecretString),
}

#[cfg(feature = "btc-client")]
impl From<BitcoinRpcAuth<'_>> for Auth {
    fn from(auth: BitcoinRpcAuth<'_>) -> Self {
        match auth {
            BitcoinRpcAuth::None => Self::None,
            BitcoinRpcAuth::Basic(user, password) => Self::UserPass(
                user.expose_secret().to_owned(),
                password.expose_secret().to_owned(),
            ),
            BitcoinRpcAuth::Bearer(token) => Self::Bearer(token.expose_secret().to_owned()),
        }
    }
}

/// Removes provider-controlled response text that can repeat a path key or header.
///
/// Preserves the error variant and status or RPC code. Classify any message-dependent
/// failures before discarding the response.
#[cfg(feature = "btc-client")]
pub fn redact_bitcoin_rpc_response(mut err: ClientError) -> ClientError {
    match &mut err {
        ClientError::Status(_, text)
        | ClientError::Server(_, text)
        | ClientError::Parse(text)
        | ClientError::Body(text)
        | ClientError::MalformedResponse(text) => *text = "response redacted".into(),
        _ => {}
    }
    err
}

impl BitcoinRpcSettings {
    /// Reads outbound overrides, keeping explicitly empty variables distinct from unset ones.
    pub fn from_env() -> Result<Self, BitcoinRpcError> {
        fn read(name: &'static str) -> Result<Option<String>, BitcoinRpcError> {
            env::var_os(name)
                .map(|s| {
                    s.into_string()
                        .map_err(|_| BitcoinRpcError::InvalidEnvironment(name))
                })
                .transpose()
        }

        Ok(Self {
            rpc_url: read("BITCOIND_RPC_URL")?.map(Into::into),
            rpc_auth: read("BITCOIND_RPC_AUTH")?,
            rpc_user: read("BITCOIND_RPC_USER")?.map(Into::into),
            rpc_password: read("BITCOIND_RPC_PASSWORD")?.map(Into::into),
            rpc_bearer_token: read("BITCOIND_RPC_BEARER_TOKEN")?.map(Into::into),
        })
    }

    /// Applies a higher-priority layer as a unit, independent of argument order.
    ///
    /// Credentials belong to an endpoint. Changing the URL drops all inherited auth.
    /// Selecting a scheme replaces lower-priority settings for other schemes only.
    pub fn apply(&mut self, overrides: Self) {
        if overrides.rpc_url.is_some() && overrides.rpc_url != self.rpc_url {
            *self = overrides;
            return;
        }

        let basic = overrides.rpc_user.is_some() || overrides.rpc_password.is_some();
        let bearer = overrides.rpc_bearer_token.is_some();
        if !basic && !bearer && overrides.rpc_auth.is_none() {
            return;
        }
        let mode = overrides.rpc_auth.as_deref();
        if basic || mode == Some("basic") {
            self.rpc_user = overrides.rpc_user.or(self.rpc_user.take());
            self.rpc_password = overrides.rpc_password.or(self.rpc_password.take());
        } else {
            self.rpc_user = None;
            self.rpc_password = None;
        }
        if bearer || mode != Some("bearer") {
            self.rpc_bearer_token = overrides.rpc_bearer_token;
        }
        self.rpc_auth = overrides.rpc_auth;
    }

    /// Resolves the endpoint and header together after all configuration layers are applied.
    pub fn resolve(&self) -> Result<(&SecretString, BitcoinRpcAuth<'_>), BitcoinRpcError> {
        let url = self
            .rpc_url
            .as_ref()
            .filter(|url| !url.expose_secret().trim().is_empty())
            .ok_or(BitcoinRpcError::MissingUrl)?;
        let mode = self.rpc_auth.as_deref();
        let basic = self.rpc_user.is_some() || self.rpc_password.is_some();
        let bearer = self.rpc_bearer_token.is_some();
        let auth = match (mode, basic, bearer) {
            (None | Some("none"), false, false) => BitcoinRpcAuth::None,
            (None | Some("basic"), _, false) => {
                let (Some(user), Some(password)) = (&self.rpc_user, &self.rpc_password) else {
                    return Err(BitcoinRpcError::Basic);
                };
                if user.expose_secret().trim().is_empty()
                    || password.expose_secret().trim().is_empty()
                {
                    return Err(BitcoinRpcError::Basic);
                }
                BitcoinRpcAuth::Basic(user, password)
            }
            (None | Some("bearer"), false, _) => {
                let token = self
                    .rpc_bearer_token
                    .as_ref()
                    .ok_or(BitcoinRpcError::Bearer)?;
                if token.expose_secret().is_empty()
                    || !token.expose_secret().bytes().all(|b| b.is_ascii_graphic())
                {
                    return Err(BitcoinRpcError::Bearer);
                }
                BitcoinRpcAuth::Bearer(token)
            }
            (None | Some("none" | "basic" | "bearer"), _, _) => {
                return Err(BitcoinRpcError::Conflict)
            }
            _ => return Err(BitcoinRpcError::InvalidMode),
        };
        Ok((url, auth))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(fields: &str) -> BitcoinRpcSettings {
        toml::from_str(&format!(
            "rpc_url = 'https://example.com/v2/private-path'\n{fields}"
        ))
        .unwrap()
    }

    #[test]
    fn selects_only_the_configured_header_and_redacts_secrets() {
        for fields in ["", "rpc_auth = 'none'"] {
            let rpc = settings(fields);
            let (url, auth) = rpc.resolve().unwrap();
            assert_eq!(url.expose_secret(), "https://example.com/v2/private-path");
            assert_eq!(auth, BitcoinRpcAuth::None);
        }
        let basic = settings("rpc_user = 'private-user'\nrpc_password = 'private-password'");
        let bearer = settings("rpc_auth = 'bearer'\nrpc_bearer_token = 'private-token'");
        assert!(matches!(
            basic.resolve().unwrap().1,
            BitcoinRpcAuth::Basic(..)
        ));
        assert!(matches!(
            bearer.resolve().unwrap().1,
            BitcoinRpcAuth::Bearer(_)
        ));
        for rpc in [basic, bearer] {
            assert!(!format!("{rpc:?} {:?}", rpc.resolve()).contains("private-"));
        }
    }

    #[test]
    fn rejects_incomplete_empty_or_conflicting_rpc_settings() {
        use BitcoinRpcError::*;
        for (fields, expected) in [
            ("rpc_user = 'user'", Basic),
            ("rpc_password = 'pass'", Basic),
            ("rpc_auth = 'basic'", Basic),
            ("rpc_user = ''\nrpc_password = 'pass'", Basic),
            ("rpc_user = 'user'\nrpc_password = ' '", Basic),
            ("rpc_auth = 'bearer'", Bearer),
            ("rpc_bearer_token = ''", Bearer),
            ("rpc_bearer_token = 'private-token with spaces'", Bearer),
            ("rpc_auth = 'none'\nrpc_password = 'pass'", Conflict),
            (
                "rpc_auth = 'basic'\nrpc_bearer_token = 'private-token'",
                Conflict,
            ),
            ("rpc_auth = 'bearer'\nrpc_user = 'user'", Conflict),
            (
                "rpc_user = 'user'\nrpc_password = 'pass'\nrpc_bearer_token = 'private-token'",
                Conflict,
            ),
            ("rpc_auth = 'private-unknown'", InvalidMode),
            ("rpc_auth = ''", InvalidMode),
        ] {
            let err = settings(fields).resolve().unwrap_err();
            assert_eq!(err, expected);
            assert!(!err.to_string().contains("private-"));
        }
        for fields in [
            "",
            "rpc_url = ''",
            "rpc_user = 'user'\nrpc_password = 'pass'",
        ] {
            let rpc: BitcoinRpcSettings = toml::from_str(fields).unwrap();
            assert_eq!(rpc.resolve(), Err(MissingUrl));
        }
    }
}
