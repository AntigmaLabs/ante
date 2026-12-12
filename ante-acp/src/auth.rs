//! Signing in to Ante from an ACP client.
//!
//! Ante keeps its own credentials, so the only login this adapter offers is a
//! terminal one: the client reruns the agent with `--login`, which hands the
//! terminal to `ante auth login`.

use std::path::Path;

use agent_client_protocol::schema::v1::{AuthMethod, AuthMethodTerminal, ClientCapabilities};
use serde_json::json;

/// The flag that turns `ante-acp` into a terminal login instead of an agent.
pub const LOGIN_FLAG: &str = "--login";
const METHOD_ID: &str = "ante-login";
const METHOD_NAME: &str = "Log in to Ante";
const METHOD_DESCRIPTION: &str = "Run `ante auth login` in a terminal";
/// The `_meta` key older clients (Zed before typed auth methods) read the
/// login command from, both on their capabilities and on the method.
const META_TERMINAL_AUTH: &str = "terminal-auth";

/// The login methods to advertise to a client with `capabilities`.
///
/// A client that supports typed terminal auth reruns its own launch command
/// with the method's `args`. A client that only knows the `_meta` form runs the
/// command named there, so it gets this binary and the `ante` it drives
/// spelled out. A client with neither cannot run a login, so it gets none.
pub fn methods(
    capabilities: &ClientCapabilities,
    agent: &Path,
    executable: &Path,
) -> Vec<AuthMethod> {
    let typed = capabilities.auth.terminal;
    let legacy = capabilities
        .meta
        .as_ref()
        .and_then(|meta| meta.get(META_TERMINAL_AUTH))
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    if !typed && !legacy {
        return Vec::new();
    }
    let mut method = AuthMethodTerminal::new(METHOD_ID, METHOD_NAME)
        .description(METHOD_DESCRIPTION.to_string())
        .args(vec![LOGIN_FLAG.to_string()]);
    if legacy {
        let terminal_auth = json!({
            "command": agent.display().to_string(),
            "args": ["--executable", executable.display().to_string(), LOGIN_FLAG],
            "label": METHOD_NAME,
        });
        method = method
            .meta(serde_json::Map::from_iter([(META_TERMINAL_AUTH.to_string(), terminal_auth)]));
    }
    vec![AuthMethod::Terminal(method)]
}

/// Run `<executable> auth login` on this terminal and return its exit code.
pub fn login(executable: &Path) -> anyhow::Result<i32> {
    use anyhow::Context;

    let status = std::process::Command::new(executable)
        .args(["auth", "login"])
        .status()
        .with_context(|| {
            format!(
                "could not run `{} auth login`; install Ante or pass --executable",
                executable.display()
            )
        })?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use agent_client_protocol::schema::v1::AuthCapabilities;

    use super::*;

    fn methods_for(capabilities: ClientCapabilities) -> serde_json::Value {
        let methods =
            methods(&capabilities, Path::new("/opt/ante/ante-acp"), Path::new("/opt/ante/ante"));
        serde_json::to_value(methods).unwrap()
    }

    #[test]
    fn none_without_terminal_support() {
        assert_eq!(methods_for(ClientCapabilities::new()), json!([]));
    }

    #[test]
    fn typed_terminal_reruns_the_agent_with_login() {
        let value =
            methods_for(ClientCapabilities::new().auth(AuthCapabilities::new().terminal(true)));
        assert_eq!(
            value,
            json!([{
                "type": "terminal",
                "id": "ante-login",
                "name": "Log in to Ante",
                "description": "Run `ante auth login` in a terminal",
                "args": ["--login"],
            }])
        );
    }

    #[test]
    fn legacy_meta_names_the_full_command() {
        let mut meta = serde_json::Map::new();
        meta.insert("terminal-auth".into(), json!(true));
        let value = methods_for(ClientCapabilities::new().meta(meta));
        assert_eq!(value[0]["type"], "terminal");
        assert_eq!(
            value[0]["_meta"]["terminal-auth"],
            json!({
                "command": "/opt/ante/ante-acp",
                "args": ["--executable", "/opt/ante/ante", "--login"],
                "label": "Log in to Ante",
            })
        );
    }
}
