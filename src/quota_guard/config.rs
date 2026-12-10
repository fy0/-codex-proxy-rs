//! 账号额度保护与账号级出站请求头配置的解析、默认值与约束

use std::collections::BTreeSet;

use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserAgentMode {
    Default,
    Passthrough,
    Custom,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundHeaderPolicy {
    pub user_agent_mode: UserAgentMode,
    pub custom_user_agent: Option<String>,
    pub strip_codex_headers: bool,
}

impl OutboundHeaderPolicy {
    #[must_use]
    pub fn is_active(&self) -> bool {
        !matches!(self.user_agent_mode, UserAgentMode::Default) || self.strip_codex_headers
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuotaGuardConfig {
    #[serde(default)]
    pub accounts: Vec<AccountRule>,
    #[serde(default = "default_max_observation_age_seconds")]
    pub max_observation_age_seconds: u64,
    #[serde(default = "default_daily_timezone")]
    pub daily_timezone: Tz,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountRule {
    pub account_id: String,
    #[serde(default = "default_limit_percent")]
    pub five_hour_limit_percent: Option<f64>,
    #[serde(default = "default_limit_percent")]
    pub weekly_limit_percent: Option<f64>,
    /// 该账号所有已记录 CPR 请求的本地日费用阈值；null 表示关闭。
    #[serde(default)]
    pub daily_limit_usd: Option<String>,
    #[serde(default)]
    pub daily_calibration: Option<super::day_window::DailyCalibration>,
    /// 该账号所有已记录 CPR 请求的累计总费用阈值（不重置）；null 表示关闭。
    #[serde(default)]
    pub total_limit_usd: Option<String>,
    #[serde(default)]
    pub total_calibration: Option<super::total::TotalCalibration>,
    /// 该账号发往上游时的 User-Agent 改写模式；null/default 沿用宿主默认。
    #[serde(default)]
    pub user_agent_mode: Option<UserAgentMode>,
    /// custom 模式的自定义 UA，或 passthrough 在客户端未传 UA 时的回退值。
    #[serde(default)]
    pub custom_user_agent: Option<String>,
    /// 是否移除 CPRS 附加的 originator / version / x-codex-* 特征请求头。
    #[serde(default)]
    pub strip_codex_headers: Option<bool>,
}

pub fn validate_user_agent_value(value: &str) -> Result<String, String> {
    if value.len() > 512 {
        return Err("自定义 User-Agent 长度不能超过 512 字节".into());
    }
    if !value.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
        return Err("自定义 User-Agent 仅允许可见 ASCII 字符，不能包含换行或控制字符".into());
    }
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("自定义 User-Agent 不能为空白".into());
    }
    Ok(trimmed.to_owned())
}

impl QuotaGuardConfig {
    pub fn parse(
        accounts: Option<&Value>,
        max_age: Option<&Value>,
        timezone: Option<&Value>,
    ) -> Result<Self, String> {
        let value = serde_json::json!({
            "accounts": accounts.cloned().unwrap_or(Value::Array(Vec::new())),
            "maxObservationAgeSeconds": max_age.cloned().unwrap_or(Value::from(300)),
            "dailyTimezone": timezone.cloned().unwrap_or(Value::from("UTC")),
        });
        Self::from_value(value)
    }

    pub fn from_value(value: Value) -> Result<Self, String> {
        if !value.is_object()
            || value.get("accounts").is_some_and(|accounts| {
                accounts
                    .as_array()
                    .is_none_or(|accounts| accounts.iter().any(|account| !account.is_object()))
            })
        {
            return Err("插件配置格式不合法".to_owned());
        }
        let mut config: Self =
            serde_json::from_value(value).map_err(|_| "插件配置格式不合法".to_owned())?;
        if !(60..=86_400).contains(&config.max_observation_age_seconds) {
            return Err("额度观测有效期必须在 60 到 86400 秒之间".to_owned());
        }
        if config.accounts.len() > 1_000 {
            return Err("受保护账号不能超过 1000 个".to_owned());
        }
        let mut account_ids = BTreeSet::new();
        for rule in &mut config.accounts {
            if rule.account_id.is_empty() || rule.account_id.trim() != rule.account_id {
                return Err("账号 ID 不能为空或包含前后空白".to_owned());
            }
            if rule.account_id.chars().count() > 256
                || rule
                    .account_id
                    .contains(['\n', '\r', '\u{2028}', '\u{2029}'])
            {
                return Err("账号 ID 不能超过 256 个字符或包含换行".to_owned());
            }
            if !account_ids.insert(rule.account_id.clone()) {
                return Err("账号 ID 不能重复".to_owned());
            }
            for limit in [rule.five_hour_limit_percent, rule.weekly_limit_percent]
                .into_iter()
                .flatten()
            {
                if !limit.is_finite() || !(0.0..=100.0).contains(&limit) {
                    return Err("额度使用率上限必须在 0 到 100 之间，或设为 null".to_owned());
                }
            }
            if let Some(calibration) = rule.daily_calibration.as_mut() {
                calibration.validate()?;
            }
            if let Some(value) = rule.daily_limit_usd.as_mut() {
                *value = super::daily::Usd::limit(value)
                    .ok_or_else(|| "每日 USD 上限必须为非负十进制字符串，最多 18 位整数和 12 位小数，或设为 null".to_owned())?
                    .text();
            }
            if let Some(calibration) = rule.total_calibration.as_mut() {
                calibration.validate()?;
            }
            if let Some(value) = rule.total_limit_usd.as_mut() {
                *value = super::daily::Usd::limit(value)
                    .ok_or_else(|| "总费用 USD 上限必须为非负十进制字符串，最多 18 位整数和 12 位小数，或设为 null".to_owned())?
                    .text();
            }
            let mode = rule.user_agent_mode.unwrap_or(UserAgentMode::Default);
            rule.custom_user_agent = match rule.custom_user_agent.as_deref() {
                None => None,
                Some("") if mode != UserAgentMode::Custom => None,
                Some(raw) => Some(validate_user_agent_value(raw)?),
            };
            if mode == UserAgentMode::Custom && rule.custom_user_agent.is_none() {
                return Err("自定义 User-Agent 模式必须填写有效的 User-Agent 字符串".to_owned());
            }
        }
        Ok(config)
    }
}

impl AccountRule {
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.windows_enabled() || self.daily_limit_usd.is_some() || self.total_limit_usd.is_some()
    }

    #[must_use]
    pub const fn windows_enabled(&self) -> bool {
        self.five_hour_limit_percent.is_some() || self.weekly_limit_percent.is_some()
    }

    #[must_use]
    pub fn outbound_header_policy(&self) -> Option<OutboundHeaderPolicy> {
        let policy = OutboundHeaderPolicy {
            user_agent_mode: self.user_agent_mode.unwrap_or(UserAgentMode::Default),
            custom_user_agent: self.custom_user_agent.clone(),
            strip_codex_headers: self.strip_codex_headers.unwrap_or(false),
        };
        policy.is_active().then_some(policy)
    }
}

const fn default_daily_timezone() -> Tz {
    chrono_tz::UTC
}

const fn default_limit_percent() -> Option<f64> {
    Some(95.0)
}

const fn default_max_observation_age_seconds() -> u64 {
    300
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn old_rules_keep_daily_and_total_disabled_and_percent_defaults() {
        let config = QuotaGuardConfig::from_value(json!({"accounts":[{"accountId":"a"}]})).unwrap();
        let rule = &config.accounts[0];
        assert_eq!(rule.daily_limit_usd, None);
        assert_eq!(rule.total_limit_usd, None);
        assert_eq!(config.daily_timezone, chrono_tz::UTC);
        assert_eq!(rule.daily_calibration, None);
        assert_eq!(rule.total_calibration, None);
        assert_eq!(rule.five_hour_limit_percent, Some(95.0));
        assert_eq!(rule.weekly_limit_percent, Some(95.0));
        assert_eq!(rule.outbound_header_policy(), None);
    }

    #[test]
    fn timezone_must_be_an_iana_zone() {
        let parsed =
            QuotaGuardConfig::from_value(json!({"dailyTimezone":"Asia/Shanghai"})).unwrap();
        assert_eq!(parsed.daily_timezone, chrono_tz::Asia::Shanghai);
        for value in [json!("UTC+08:00"), json!("unknown"), json!(8), json!(null)] {
            assert!(QuotaGuardConfig::from_value(json!({"dailyTimezone":value})).is_err());
        }
    }

    #[test]
    fn daily_and_total_limits_are_decimal_strings_and_zero_is_enabled() {
        let config = QuotaGuardConfig::from_value(json!({"accounts":[{
            "accountId":"a","fiveHourLimitPercent":null,"weeklyLimitPercent":null,
            "dailyLimitUsd":"0000.000","totalLimitUsd":"0050.2500"
        }]}))
        .unwrap();
        let rule = &config.accounts[0];
        assert_eq!(rule.daily_limit_usd.as_deref(), Some("0"));
        assert_eq!(rule.total_limit_usd.as_deref(), Some("50.25"));
        assert!(rule.is_enabled());
        assert!(!rule.windows_enabled());
        assert!(!super::super::unavailable(rule).excluded);
        for field in ["dailyLimitUsd", "totalLimitUsd"] {
            for value in [
                json!(1),
                json!(-1),
                json!("-1"),
                json!("1e2"),
                json!(" 1"),
                json!("0.0000000000001"),
                json!("1000000000000000000"),
            ] {
                assert!(
                    QuotaGuardConfig::from_value(json!({"accounts":[{
                        "accountId":"a", field: value
                    }]}))
                    .is_err(),
                    "{field}={value}"
                );
            }
        }
    }

    #[test]
    fn outbound_user_agent_rules_validate_modes_and_ascii_values() {
        let custom = QuotaGuardConfig::from_value(json!({"accounts":[{
            "accountId":"api-1",
            "fiveHourLimitPercent":null,
            "weeklyLimitPercent":null,
            "userAgentMode":"custom",
            "customUserAgent":"  OpenAI/JS 4.104.0  ",
            "stripCodexHeaders":true
        }]}))
        .unwrap();
        let policy = custom.accounts[0].outbound_header_policy().unwrap();
        assert_eq!(policy.user_agent_mode, UserAgentMode::Custom);
        assert_eq!(
            policy.custom_user_agent.as_deref(),
            Some("OpenAI/JS 4.104.0")
        );
        assert!(policy.strip_codex_headers);
        assert!(!custom.accounts[0].is_enabled());

        let passthrough = QuotaGuardConfig::from_value(json!({"accounts":[{
            "accountId":"api-2",
            "userAgentMode":"passthrough",
            "customUserAgent":""
        }]}))
        .unwrap();
        let policy = passthrough.accounts[0].outbound_header_policy().unwrap();
        assert_eq!(policy.user_agent_mode, UserAgentMode::Passthrough);
        assert_eq!(policy.custom_user_agent, None);
        assert!(!policy.strip_codex_headers);

        for bad in [
            json!({"accountId":"a","userAgentMode":"custom"}),
            json!({"accountId":"a","userAgentMode":"custom","customUserAgent":"   "}),
            json!({"accountId":"a","userAgentMode":"custom","customUserAgent":"bad\r\nheader"}),
            json!({"accountId":"a","userAgentMode":"passthrough","customUserAgent":"中文UA"}),
            json!({"accountId":"a","userAgentMode":"unknown"}),
        ] {
            assert!(
                QuotaGuardConfig::from_value(json!({"accounts":[bad]})).is_err(),
                "{bad}"
            );
        }
    }
}
