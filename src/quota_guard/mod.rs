//! 基于 Apache-2.0 的 cpr-quota-guard v0.2.3 配额保护逻辑；
//! 五小时、周窗口、本地自然日与累计总费用仅在已知超限时拦截，未知状态保留提示。
mod config;
mod daily;
mod day_window;
mod host_calls;
mod policy;
mod runtime;
mod total;
pub use config::{AccountRule, OutboundHeaderPolicy, QuotaGuardConfig, UserAgentMode};
pub use daily::{DailyUsage, daily_usage};
pub use day_window::DailyCalibration;
pub(crate) use host_calls::limited as limit_host_call;
pub use policy::{Assessment, add_daily, add_total, assess, unavailable};
pub use runtime::{QuotaGuard, protected_ids, refresh_daily_overview};
pub use total::{TotalCalibration, TotalUsage, total_usage};
