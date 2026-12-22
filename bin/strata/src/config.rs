//! Configuration override parsing and application logic.

use strata_config::{BitcoinRpcSettings, Config};
use toml::value::Table;

use crate::errors::{ConfigError, InitError};

/// Applies TOML, environment and command line settings in increasing priority order.
pub(crate) fn parse_config(
    mut config: toml::Value,
    env: BitcoinRpcSettings,
    overrides: &[String],
) -> Result<Config, InitError> {
    let table = config
        .as_table_mut()
        .ok_or(ConfigError::TraverseNonTableAt {
            key: "<root>".to_string(),
            path: "".to_string(),
        })?;
    // Serde type errors can quote an entire numeric token or password.
    if let Some(bitcoind) = table.get("bitcoind").and_then(toml::Value::as_table) {
        for (key, value) in bitcoind {
            match key.as_str() {
                "rpc_url" | "rpc_auth" | "rpc_user" | "rpc_password" | "rpc_bearer_token" => {
                    if !value.is_str() {
                        return Err(ConfigError::BitcoinRpcType(key.clone()).into());
                    }
                }
                _ if key.starts_with("rpc_") => {
                    return Err(ConfigError::UnknownBitcoinRpcOption.into());
                }
                _ => {}
            }
        }
    }

    let mut rpc = BitcoinRpcSettings::default();
    for arg in overrides {
        let (key, value) = arg.split_once('=').ok_or(ConfigError::MalformedOverride)?;
        // RPC values are opaque. In particular, passwords like 00123 and true are strings.
        match key {
            "bitcoind.rpc_url" => rpc.rpc_url = Some(value.to_owned().into()),
            "bitcoind.rpc_user" => rpc.rpc_user = Some(value.to_owned().into()),
            "bitcoind.rpc_password" => rpc.rpc_password = Some(value.to_owned().into()),
            "bitcoind.rpc_bearer_token" => rpc.rpc_bearer_token = Some(value.to_owned().into()),
            "bitcoind.rpc_auth" => rpc.rpc_auth = Some(value.to_owned()),
            _ if key.starts_with("bitcoind.rpc_") => {
                return Err(ConfigError::UnknownBitcoinRpcOption.into());
            }
            _ => apply_override_inner(key, key, parse_value(value), table)?,
        }
    }

    let mut config = config.try_into::<Config>().map_err(InitError::TomlParse)?;
    config.bitcoind.rpc.apply(env);
    config.bitcoind.rpc.apply(rpc);
    config.bitcoind.rpc.resolve()?;
    Ok(config)
}

fn apply_override_inner(
    original_path: &str,
    remaining_path: &str,
    value: toml::Value,
    table: &mut Table,
) -> Result<(), ConfigError> {
    match remaining_path.split_once(".") {
        None => {
            table.insert(remaining_path.to_string(), value);
            Ok(())
        }
        Some((key, rest)) => match table.get_mut(key) {
            Some(toml::Value::Table(t)) => apply_override_inner(original_path, rest, value, t),
            Some(_) => Err(ConfigError::TraverseNonTableAt {
                key: key.to_string(),
                path: original_path.to_string(),
            }),
            None => Err(ConfigError::MissingKey {
                key: key.to_string(),
                path: original_path.to_string(),
            }),
        },
    }
}

/// Parses a string into a toml value. First tries as `i64`, then as `bool` and then defaults to
/// `String`.
fn parse_value(str_value: &str) -> toml::Value {
    str_value
        .parse::<i64>()
        .map(toml::Value::Integer)
        .or_else(|_| str_value.parse::<bool>().map(toml::Value::Boolean))
        .unwrap_or_else(|_| toml::Value::String(str_value.to_string()))
}

#[cfg(test)]
mod tests {
    use argh::FromArgs;
    use bitcoind_async_client::Auth;
    use strata_config::BitcoinRpcError;

    use super::*;
    use crate::args::Args;

    fn checkpoint_config(env: BitcoinRpcSettings, options: &[&str]) -> Result<Config, InitError> {
        let mut args = vec!["-c", "config.toml"];
        for option in options {
            args.extend(["-o", option]);
        }
        let args = Args::from_args(&["strata"], &args).unwrap();
        let toml = toml::from_str(include_str!(
            "../../../docker/configs/config.checkpoint-sync.toml"
        ))
        .unwrap();
        parse_config(toml, env, &args.get_all_overrides()?)
    }

    fn auth(env: BitcoinRpcSettings, options: &[&str]) -> Auth {
        checkpoint_config(env, options)
            .unwrap()
            .bitcoind
            .rpc
            .resolve()
            .unwrap()
            .1
            .into()
    }

    #[test]
    fn bundled_credentials_stay_on_the_bundled_endpoint() {
        let local = BitcoinRpcSettings::default();
        assert_eq!(
            auth(local.clone(), &[]),
            Auth::UserPass("bitcoin".into(), "bitcoin".into())
        );
        assert_eq!(auth(local.clone(), &["bitcoind.rpc_auth=none"]), Auth::None);
        assert_eq!(
            auth(
                local.clone(),
                &["bitcoind.rpc_url=https://rpc.example/v2/key"]
            ),
            Auth::None
        );
        let hosted = BitcoinRpcSettings {
            rpc_url: Some("https://rpc.example/v2/key".to_owned().into()),
            ..local
        };
        assert_eq!(auth(hosted.clone(), &[]), Auth::None);
        let err = checkpoint_config(hosted, &["bitcoind.rpc_user=00123"]).unwrap_err();
        assert!(matches!(err, InitError::BitcoinRpc(BitcoinRpcError::Basic)));
    }

    #[test]
    fn cli_overrides_env_and_preserves_opaque_strings_in_any_order() {
        let env = BitcoinRpcSettings {
            rpc_url: Some("https://rpc.example".to_owned().into()),
            rpc_bearer_token: Some("from-env".to_owned().into()),
            ..Default::default()
        };
        assert_eq!(auth(env.clone(), &[]), Auth::Bearer("from-env".into()));
        assert_eq!(auth(env.clone(), &["bitcoind.rpc_auth=none"]), Auth::None);
        assert_eq!(
            auth(env.clone(), &["bitcoind.rpc_url=https://other.example"]),
            Auth::None
        );
        for token in ["00123", "true", "abc=="] {
            assert_eq!(
                auth(
                    env.clone(),
                    &[
                        &format!("bitcoind.rpc_bearer_token={token}"),
                        "bitcoind.rpc_auth=bearer"
                    ]
                ),
                Auth::Bearer(token.to_owned())
            );
        }
        let config = checkpoint_config(
            env,
            &[
                "bitcoind.rpc_password=true",
                "bitcoind.rpc_url=https://other.example/wallet/one?a=b==",
                "bitcoind.rpc_user=00123",
                "bitcoind.retry_count=3",
            ],
        )
        .unwrap();
        let (url, auth) = config.bitcoind.rpc.resolve().unwrap();
        assert_eq!(
            url.expose_secret(),
            "https://other.example/wallet/one?a=b=="
        );
        assert_eq!(
            Auth::from(auth),
            Auth::UserPass("00123".into(), "true".into())
        );
        assert_eq!(config.bitcoind.retry_count, Some(3));
    }

    #[test]
    fn unquoted_credentials_do_not_appear_in_toml_errors() {
        let config = toml::from_str("[bitcoind]\nrpc_bearer_token = 123456789").unwrap();
        let err = parse_config(config, BitcoinRpcSettings::default(), &[]).unwrap_err();
        assert!(err.to_string().contains("rpc_bearer_token"));
        assert!(!format!("{err:?} {err}").contains("123456789"));
    }

    #[test]
    fn invalid_overrides_fail_without_disclosing_the_value() {
        for overrides in [
            vec!["bitcoind.rpc_url https://example.com/private-key"],
            vec!["bitcoind.rpc_url https://example.com/private-key?query=x"],
            vec!["bitcoind.rpc_bearer_token private-key=="],
            vec![
                "bitcoind.rpc_auth=none",
                "bitcoind.rpc_bearer_token=private-key",
            ],
            vec!["bitcoind.rpc_auth=private-key"],
            vec!["bitcoind.rpc_bearer_token="],
        ] {
            let err = checkpoint_config(BitcoinRpcSettings::default(), &overrides).unwrap_err();
            assert!(!format!("{err:?} {err}").contains("private-key"));
        }
    }
}
