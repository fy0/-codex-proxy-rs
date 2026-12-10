//! 账号级出站请求头改写：支持 User-Agent 透传/自定义/移除，以及移除 Codex 特征请求头。
//! 仅作用于 middleware.outbound 阶段显式配置的账号，绝不修改认证头或传输必需头。

use gateway_plugin_sdk::{
    PluginFault,
    call::middleware::MiddlewareHeader,
    client::{OutboundCall, OutboundRequest},
};

use crate::{
    config::Config,
    quota_guard::{OutboundHeaderPolicy, UserAgentMode},
};

const MAX_INBOUND_UA_BYTES: usize = 1024;

fn is_codex_signature_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("originator")
        || name.eq_ignore_ascii_case("version")
        || name
            .as_bytes()
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"x-codex-"))
        || name
            .as_bytes()
            .get(..24)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"x-openai-internal-codex-"))
}

fn inbound_user_agent(headers: &[MiddlewareHeader]) -> Option<Vec<u8>> {
    let raw = headers
        .iter()
        .find(|header| header.name.eq_ignore_ascii_case("user-agent"))
        .map(|header| header.value.as_slice())?;
    if raw.is_empty()
        || raw.len() > MAX_INBOUND_UA_BYTES
        || !raw.iter().all(|byte| (0x20..=0x7e).contains(byte))
    {
        return None;
    }
    let text = std::str::from_utf8(raw).ok()?.trim();
    (!text.is_empty()).then(|| text.as_bytes().to_vec())
}

pub fn apply_policy(
    headers: &mut Vec<MiddlewareHeader>,
    policy: &OutboundHeaderPolicy,
    inbound_headers: Option<&[MiddlewareHeader]>,
) {
    if policy.strip_codex_headers {
        headers.retain(|header| !is_codex_signature_header(&header.name));
    }
    match policy.user_agent_mode {
        UserAgentMode::Default => {}
        UserAgentMode::Remove => {
            headers.retain(|header| !header.name.eq_ignore_ascii_case("user-agent"));
        }
        UserAgentMode::Custom => {
            headers.retain(|header| !header.name.eq_ignore_ascii_case("user-agent"));
            if let Some(value) = policy.custom_user_agent.as_deref() {
                headers.push(MiddlewareHeader {
                    name: "user-agent".to_owned(),
                    value: value.as_bytes().to_vec(),
                });
            }
        }
        UserAgentMode::Passthrough => {
            headers.retain(|header| !header.name.eq_ignore_ascii_case("user-agent"));
            let replacement = inbound_headers.and_then(inbound_user_agent).or_else(|| {
                policy
                    .custom_user_agent
                    .as_deref()
                    .map(|value| value.as_bytes().to_vec())
            });
            if let Some(value) = replacement {
                headers.push(MiddlewareHeader {
                    name: "user-agent".to_owned(),
                    value,
                });
            }
        }
    }
}

pub async fn handle_outbound(
    call: OutboundCall,
    config: &Config,
) -> Result<OutboundRequest, PluginFault> {
    let OutboundCall {
        context,
        metadata,
        mut request,
        next,
        ..
    } = call;
    if let Some(policy) = config.outbound_headers.get(&metadata.account_id) {
        let inbound = context.request.as_deref().map(|req| req.headers.as_slice());
        apply_policy(&mut request.head.headers, policy, inbound);
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(name: &str, value: &str) -> MiddlewareHeader {
        MiddlewareHeader {
            name: name.into(),
            value: value.as_bytes().to_vec(),
        }
    }

    fn find<'a>(headers: &'a [MiddlewareHeader], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .and_then(|h| std::str::from_utf8(&h.value).ok())
    }

    fn codex_outbound_headers() -> Vec<MiddlewareHeader> {
        vec![
            header("authorization", "Bearer sk-test"),
            header("content-type", "application/json"),
            header("accept", "text/event-stream"),
            header("openai-beta", "responses_websockets=2026-02-06"),
            header("user-agent", "codex_cli_rs/0.176.0 (Linux; x86_64)"),
            header("originator", "codex_cli_rs"),
            header("version", "0.176.0"),
            header("x-codex-installation-id", "inst-1"),
            header("x-codex-routing-hint", "model=gpt-5.4"),
            header("x-openai-internal-codex-residency", "us"),
        ]
    }

    #[test]
    fn passthrough_replaces_codex_ua_and_strips_codex_signatures_without_touching_auth() {
        let mut headers = codex_outbound_headers();
        let inbound = vec![header("User-Agent", "OpenAI/Python 1.99.0")];
        let policy = OutboundHeaderPolicy {
            user_agent_mode: UserAgentMode::Passthrough,
            custom_user_agent: Some("Fallback-UA/1.0".into()),
            strip_codex_headers: true,
        };
        apply_policy(&mut headers, &policy, Some(&inbound));
        assert_eq!(find(&headers, "user-agent"), Some("OpenAI/Python 1.99.0"));
        assert_eq!(find(&headers, "authorization"), Some("Bearer sk-test"));
        assert_eq!(find(&headers, "content-type"), Some("application/json"));
        assert_eq!(
            find(&headers, "openai-beta"),
            Some("responses_websockets=2026-02-06")
        );
        for stripped in [
            "originator",
            "version",
            "x-codex-installation-id",
            "x-codex-routing-hint",
            "x-openai-internal-codex-residency",
        ] {
            assert_eq!(find(&headers, stripped), None, "{stripped}");
        }
    }

    #[test]
    fn passthrough_falls_back_or_removes_when_inbound_ua_is_missing_or_invalid() {
        let policy_with_fallback = OutboundHeaderPolicy {
            user_agent_mode: UserAgentMode::Passthrough,
            custom_user_agent: Some("OpenAI/JS 4.104.0".into()),
            strip_codex_headers: false,
        };
        let mut headers = codex_outbound_headers();
        let invalid = vec![header("user-agent", "bad\r\ninjected")];
        apply_policy(&mut headers, &policy_with_fallback, Some(&invalid));
        assert_eq!(find(&headers, "user-agent"), Some("OpenAI/JS 4.104.0"));
        // strip_codex_headers = false preserves originator/version.
        assert_eq!(find(&headers, "originator"), Some("codex_cli_rs"));

        let policy_without_fallback = OutboundHeaderPolicy {
            user_agent_mode: UserAgentMode::Passthrough,
            custom_user_agent: None,
            strip_codex_headers: true,
        };
        let mut headers = codex_outbound_headers();
        apply_policy(&mut headers, &policy_without_fallback, None);
        assert_eq!(find(&headers, "user-agent"), None);
        assert_eq!(find(&headers, "originator"), None);
    }

    #[test]
    fn custom_and_remove_modes_control_user_agent_deterministically() {
        let mut headers = codex_outbound_headers();
        let custom = OutboundHeaderPolicy {
            user_agent_mode: UserAgentMode::Custom,
            custom_user_agent: Some("Mozilla/5.0 CustomClient/2.0".into()),
            strip_codex_headers: true,
        };
        apply_policy(
            &mut headers,
            &custom,
            Some(&[header("user-agent", "ignored")]),
        );
        assert_eq!(
            find(&headers, "user-agent"),
            Some("Mozilla/5.0 CustomClient/2.0")
        );

        let mut headers = codex_outbound_headers();
        let remove = OutboundHeaderPolicy {
            user_agent_mode: UserAgentMode::Remove,
            custom_user_agent: None,
            strip_codex_headers: false,
        };
        apply_policy(&mut headers, &remove, None);
        assert_eq!(find(&headers, "user-agent"), None);
        assert_eq!(find(&headers, "originator"), Some("codex_cli_rs"));
    }
}
