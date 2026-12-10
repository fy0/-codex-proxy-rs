use std::collections::HashMap;

use serde_json::Value;

pub const IMAGE_MODELS: &[&str] = &[
    "gpt-image-2.6-sunburst",
    "gpt-image-2.6-flare",
    "gpt-image-2.5-sunburst",
    "gpt-image-2.5-flare",
    "gpt-image-2.5-sunburst-2026-09-08",
    "gpt-image-2.5-flare-2026-09-08",
    "gpt-image-2",
    "gpt-image-1.5",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// 参照官方 Codex：已知支持原生 Images 的模型使用原生协议。
    Auto,
    /// 兼容旧图像服务时通过 Responses image_generation 工具执行。
    Responses,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub driver: String,
    pub mode: Mode,
    pub timeout_ms: u64,
    pub image_account_ids: Vec<String>,
    pub image_group_ids: Vec<String>,
    /// 对外发布和实际允许调用的生图模型；仅配置在此处的模型开放。
    pub image_models: Vec<String>,
    /// 旧任务归档目录；未填写时使用操作系统临时目录。
    pub legacy_image_storage_dir: Option<String>,
    /// 旧后台并发兼容值；即时页面调用由 CPR Core 管理账号租约。
    pub concurrency_per_account: usize,
    pub quota_guard: crate::quota_guard::QuotaGuardConfig,
    pub outbound_headers: HashMap<String, crate::quota_guard::OutboundHeaderPolicy>,
}

impl Config {
    pub fn from_configuration(value: &Value) -> Result<Self, String> {
        let config = value
            .as_object()
            .ok_or("plugin configuration must be an object")?;
        let driver = match config.get("driverModel") {
            Some(Value::String(value)) => value.clone(),
            None => "gpt-5.6-luna".to_owned(),
            _ => return Err("driverModel must be a string".into()),
        };
        if driver.is_empty()
            || driver.len() > 128
            || driver
                .split('/')
                .any(|segment| segment.is_empty() || matches!(segment, "." | ".."))
            || !driver.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/')
            })
        {
            return Err("driverModel is not a valid Responses model ID".into());
        }
        let mode = match config.get("bridgeMode").and_then(Value::as_str) {
            None | Some("auto") => Mode::Auto,
            Some("responses") => Mode::Responses,
            _ => return Err("bridgeMode must be auto or responses".into()),
        };
        let timeout_ms = match config.get("timeoutMs") {
            None => 300_000,
            Some(value) => value.as_u64().ok_or("timeoutMs must be an integer")?,
        };
        if !(30_000..=600_000).contains(&timeout_ms) {
            return Err("timeoutMs must be within 30000..600000".into());
        }
        let image_account_ids = id_list(config.get("imageAccountIds"), "imageAccountIds")?;
        let image_group_ids = id_list(config.get("imageGroupIds"), "imageGroupIds")?;
        let image_models = image_model_list(config.get("imageModels"))?;
        // imageStorageDir 和 backgroundConcurrency 仅用于旧版配置升级兼容，
        // 不再是新安装的必填项；后台执行已停用，旧并发值只用于配置兼容。
        let legacy_image_storage_dir = match config.get("imageStorageDir") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) if value.is_empty() => None,
            Some(Value::String(value)) => {
                let path = std::path::Path::new(value);
                if !path.is_absolute()
                    || value.len() > 1024
                    || path
                        .components()
                        .any(|part| matches!(part, std::path::Component::ParentDir))
                {
                    return Err("old imageStorageDir must be an absolute path".into());
                }
                Some(value.clone())
            }
            _ => return Err("old imageStorageDir must be a string".into()),
        };
        if let Some(old) = config.get("backgroundConcurrency") {
            if old
                .as_u64()
                .is_none_or(|number| !(1..=64).contains(&number))
            {
                return Err("legacy backgroundConcurrency must be within 1..64".into());
            }
        }
        let concurrency_per_account = config
            .get("concurrencyPerAccount")
            .map(|value| {
                value
                    .as_u64()
                    .ok_or("concurrencyPerAccount must be an integer")
            })
            .transpose()?
            .unwrap_or(8);
        if !(1..=32).contains(&concurrency_per_account) {
            return Err("concurrencyPerAccount must be within 1..32".into());
        }
        let quota_guard = crate::quota_guard::QuotaGuardConfig::parse(
            config.get("quotaGuard"),
            config.get("maxObservationAgeSeconds"),
            config.get("dailyTimezone"),
        )?;
        if config.keys().any(|key| {
            !matches!(
                key.as_str(),
                "driverModel"
                    | "bridgeMode"
                    | "timeoutMs"
                    | "imageAccountIds"
                    | "imageGroupIds"
                    | "imageModels"
                    | "imageStorageDir"
                    | "backgroundConcurrency"
                    | "concurrencyPerAccount"
                    | "quotaGuard"
                    | "maxObservationAgeSeconds"
                    | "dailyTimezone"
            )
        }) {
            return Err("plugin configuration contains unknown fields".into());
        }
        let outbound_headers = quota_guard
            .accounts
            .iter()
            .filter_map(|rule| {
                rule.outbound_header_policy()
                    .map(|policy| (rule.account_id.clone(), policy))
            })
            .collect();
        Ok(Self {
            driver,
            mode,
            timeout_ms,
            image_account_ids,
            image_group_ids,
            image_models,
            legacy_image_storage_dir,
            concurrency_per_account: concurrency_per_account as usize,
            quota_guard,
            outbound_headers,
        })
    }

    pub fn has_image_scope(&self) -> bool {
        !self.image_account_ids.is_empty() || !self.image_group_ids.is_empty()
    }

    /// 校验图片模型的安全 ID 形状；并不据此宣称上游具备真实生图能力。
    pub fn is_image_model(model: &str) -> bool {
        model.len() <= 128
            && model.starts_with("gpt-image-")
            && model.len() > "gpt-image-".len()
            && model
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    }

    pub fn enabled_image_model(&self, model: &str) -> bool {
        self.image_models
            .iter()
            .any(|configured| configured == model)
    }

    pub fn use_responses(&self, model: &str) -> bool {
        if !self.enabled_image_model(model) {
            return false;
        }
        if self.mode == Mode::Responses {
            return true;
        }
        // Auto 只将明确需要兼容的旧款 gpt-image-1 转为 Responses；
        // 其余显式注册的新模型沿用官方 Codex 原生 Images 路径。
        model == "gpt-image-1"
    }
}

fn image_model_list(value: Option<&Value>) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(IMAGE_MODELS.iter().map(|name| (*name).to_owned()).collect());
    };
    let values = value.as_array().ok_or("imageModels must be an array")?;
    if values.len() > 32 {
        return Err("imageModels cannot contain more than 32 model IDs".into());
    }
    let mut models: Vec<String> = Vec::with_capacity(values.len());
    for value in values {
        let model = value.as_str().ok_or("imageModels must contain strings")?;
        if !Config::is_image_model(model) {
            return Err(format!("invalid imageModels entry: {model}"));
        }
        if models.iter().any(|item| item == model) {
            return Err("imageModels cannot contain duplicate IDs".into());
        }
        models.push(model.to_owned());
    }
    Ok(models)
}

fn id_list(value: Option<&Value>, name: &str) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let items = value
        .as_array()
        .ok_or_else(|| format!("{name} must be an array"))?;
    if items.len() > 256 {
        return Err(format!("{name} cannot contain more than 256 IDs"));
    }
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let id = item
            .as_str()
            .ok_or_else(|| format!("{name} must contain only strings"))?;
        if id.is_empty() || id.len() > 128 || id.chars().any(char::is_control) {
            return Err(format!("{name} contains an invalid ID"));
        }
        if parsed.iter().any(|previous| previous == id) {
            return Err(format!("{name} contains a duplicate ID"));
        }
        parsed.push(id.to_owned());
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_mode_prefers_codex_native_images() {
        let cfg = Config::from_configuration(&serde_json::json!({})).unwrap();
        assert!(!cfg.use_responses("gpt-image-1"));
        assert!(!cfg.use_responses("gpt-image-2"));
        assert!(!cfg.use_responses("gpt-image-2.6-sunburst"));
        assert!(!cfg.use_responses("gpt-image-2.6-flare"));
        assert!(cfg.enabled_image_model("gpt-image-2.6-sunburst"));
        assert!(cfg.enabled_image_model("gpt-image-2.6-flare"));
        assert!(cfg.enabled_image_model("gpt-image-2.5-sunburst"));
        assert!(!cfg.enabled_image_model("gpt-image-1"));
        assert!(!cfg.use_responses("random-chat-model"));
    }

    #[test]
    fn configured_driver_takes_effect() {
        let cfg = Config::from_configuration(&serde_json::json!({
            "driverModel":"gpt-6", "bridgeMode":"responses", "timeoutMs":480000
        }))
        .unwrap();
        assert_eq!(cfg.driver, "gpt-6");
        assert_eq!(cfg.mode, Mode::Responses);
        assert_eq!(cfg.timeout_ms, 480000);
        assert!(cfg.use_responses("gpt-image-2"));
    }

    #[test]
    fn image_pool_is_explicit_and_no_scope_defaults_fail_closed() {
        let empty = Config::from_configuration(&serde_json::json!({})).unwrap();
        assert!(!empty.has_image_scope());
        let chosen = Config::from_configuration(&serde_json::json!({
            "imageAccountIds":["acc-A","acc-B"],"imageGroupIds":["grp-images"]
        }))
        .unwrap();
        assert!(chosen.has_image_scope());
        assert_eq!(chosen.image_account_ids, vec!["acc-A", "acc-B"]);
    }

    #[test]
    fn image_models_are_configurable_without_exposing_unlisted_models() {
        let selected = Config::from_configuration(&serde_json::json!({
            "imageModels":["gpt-image-2","gpt-image-3-preview"],
            "imageAccountIds":["account-a"]
        }))
        .unwrap();
        assert_eq!(
            selected.image_models,
            vec!["gpt-image-2", "gpt-image-3-preview"]
        );
        assert!(selected.enabled_image_model("gpt-image-3-preview"));
        assert!(!selected.enabled_image_model("gpt-image-1"));
        assert!(!selected.use_responses("gpt-image-1"));
        assert!(!selected.use_responses("gpt-image-3-preview"));
        let empty = Config::from_configuration(&serde_json::json!({"imageModels":[]})).unwrap();
        assert!(empty.image_models.is_empty());
    }

    #[test]
    fn defaults_to_eight_per_account_and_accepts_old_config() {
        let cfg = Config::from_configuration(&serde_json::json!({})).unwrap();
        assert_eq!(cfg.concurrency_per_account, 8);
        assert!(cfg.legacy_image_storage_dir.is_none());
        let old = Config::from_configuration(&serde_json::json!({
            "backgroundConcurrency": 2, "imageStorageDir": "/tmp/my-old-images"
        }))
        .unwrap();
        assert_eq!(old.concurrency_per_account, 8);
        assert_eq!(
            old.legacy_image_storage_dir.as_deref(),
            Some("/tmp/my-old-images")
        );
        let high =
            Config::from_configuration(&serde_json::json!({"concurrencyPerAccount": 16})).unwrap();
        assert_eq!(high.concurrency_per_account, 16);
    }

    #[test]
    fn rejects_invalid_configuration() {
        for value in [
            serde_json::json!({"driverModel":"../../bad"}),
            serde_json::json!({"driverModel":""}),
            serde_json::json!({"timeoutMs":100}),
            serde_json::json!({"timeoutMs":null}),
            serde_json::json!({"bridgeMode":"unknown"}),
            serde_json::json!({"concurrencyPerAccount":0}),
            serde_json::json!({"concurrencyPerAccount":33}),
            serde_json::json!({"imageGroupIds":"wrong"}),
            serde_json::json!({"imageAccountIds":["same","same"]}),
            serde_json::json!({"imageModels":"gpt-image-2"}),
            serde_json::json!({"imageModels":["gpt-image-2","gpt-image-2"]}),
            serde_json::json!({"imageModels":["chat-model"]}),
            serde_json::json!({"imageModels":["gpt-image-2/path"]}),
            serde_json::json!({"imageModels":["gpt-image-"]}),
            serde_json::json!({"unexpected":true}),
        ] {
            assert!(Config::from_configuration(&value).is_err(), "{value}");
        }
    }
}
