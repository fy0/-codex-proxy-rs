//! 基于宿主聚合统计接口的账号级累计总费用保护（不按日/周重置）。
//!
//! 通过官方 `host.query_usage_statistics` 读取账号全局总计行（`group = null`），
//! 支持持久化手工校准基准（`amountUsd` + `atMs`），不随换日或时区切换失效。
//! 仅在已知总费用达到上限或显式配置为 0 时拦截，未知或读取失败只提示不误封。

use std::{
    collections::HashMap,
    future::Future,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::services::usage::{
        QueryUsageStatistics, UsageGrouping, UsageReadBatch, UsageReadFilter, UsageReadItem,
        UsageRecordFilter,
    },
    client::HostClient,
};
use serde::{Deserialize, Serialize};

use super::{config::AccountRule, daily::Usd};

const MAX_CACHE_ACCOUNTS: usize = 1_000;
const MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(15);
const REFRESH_TIMEOUT: Duration = Duration::from_millis(4_500);
const COVERAGE_TTL: Duration = Duration::from_secs(60);
const PROBE_WINDOW_MS: i64 = 3_600_000;
/// 限制未校准时的最大回溯跨度，防止极早期时间戳触发过大的时间桶展开。
const MAX_LOOKBACK_MS: i64 = 730 * 86_400_000;
const ANALYTICS_LAG_WARN_SECONDS: u64 = 60;

/// 用户确认的账号当前累计总金额；不随换日或时区切换失效，直至修改或清除。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TotalCalibration {
    pub amount_usd: String,
    pub at_ms: i64,
}

impl TotalCalibration {
    pub fn new(amount: &str, now_ms: i64) -> Result<Self, String> {
        let amount_usd = Usd::limit(amount)
            .ok_or("总费用校准金额必须为非负十进制字符串，最多 18 位整数和 12 位小数")?
            .text();
        if now_ms < 0 || DateTime::<Utc>::from_timestamp_millis(now_ms).is_none() {
            return Err("总费用校准时间戳无效".into());
        }
        Ok(Self {
            amount_usd,
            at_ms: now_ms,
        })
    }

    pub(super) fn validate(&mut self) -> Result<(), String> {
        let normalized = Self::new(&self.amount_usd, self.at_ms)?;
        self.amount_usd = normalized.amount_usd;
        Ok(())
    }

    #[must_use]
    pub const fn active_at(&self, now_ms: i64) -> bool {
        self.at_ms >= 0 && self.at_ms <= now_ms
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TotalStatus {
    Disabled,
    Ready,
    Reached,
    Unknown,
    Stale,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TotalIncompleteReason {
    NotObserved,
    CalibrationChanged,
    UnpricedRecords,
    UnsupportedCost,
    AnalyticsLagging,
    RangeTruncated,
    ReadFailed,
    ReadTimeout,
    ObservationStale,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TotalUsage {
    pub limit_usd: Option<String>,
    /// 用于总限额判断：原账本累计总计，或手工校准基准加校准后新增费用。
    pub used_usd: Option<String>,
    pub remaining_usd: Option<String>,
    pub status: TotalStatus,
    pub complete: bool,
    pub incomplete_reasons: Vec<TotalIncompleteReason>,
    pub known_cost_count: u64,
    pub unknown_cost_count: u64,
    pub ledger_used_usd: Option<String>,
    pub post_calibration_used_usd: Option<String>,
    pub calibration: Option<TotalCalibration>,
    pub observed_at_ms: Option<i64>,
    pub coverage_start_ms: Option<i64>,
    pub currency: &'static str,
}

impl TotalUsage {
    #[must_use]
    pub const fn excluded(&self) -> bool {
        matches!(self.status, TotalStatus::Reached)
    }
}

#[derive(Debug, Clone, Default)]
struct StatsTotal {
    total: Usd,
    known_cost_count: u64,
    unknown_cost_count: u64,
    unpriced: bool,
    unsupported: bool,
    analytics_lagging: bool,
    range_truncated: bool,
    coverage_start_ms: Option<i64>,
}

impl StatsTotal {
    fn from_batch(batch: &UsageReadBatch, range_truncated: bool) -> Self {
        let mut stats = Self {
            range_truncated,
            ..Self::default()
        };
        if let Some(analytics) = &batch.observation.analytics {
            stats.coverage_start_ms = analytics.coverage_start_ms;
            if analytics.state != "ready" || analytics.lag_seconds > ANALYTICS_LAG_WARN_SECONDS {
                stats.analytics_lagging = true;
            }
        }
        let Some(row) = batch.items.iter().find_map(|item| match item {
            UsageReadItem::Statistics(row) if row.group.is_none() => Some(row),
            _ => None,
        }) else {
            return stats;
        };
        stats.known_cost_count = row
            .metrics
            .cost_coverage
            .provider_reported
            .get()
            .saturating_add(row.metrics.cost_coverage.calculated.get());
        stats.unknown_cost_count = row.metrics.cost_coverage.unavailable.get();
        stats.unpriced = stats.unknown_cost_count > 0;
        for cost in &row.metrics.costs {
            if cost.currency != "USD" {
                stats.unsupported = true;
                continue;
            }
            match Usd::cost(&cost.amount).and_then(|value| stats.total.checked_add(value)) {
                Some(sum) => stats.total = sum,
                None => stats.unsupported = true,
            }
        }
        stats
    }

    fn known_amount(&self, read_ok: bool) -> Option<Usd> {
        (self.known_cost_count > 0 || (read_ok && self.unknown_cost_count == 0))
            .then_some(self.total)
    }

    fn retain_known_lower_bound(&mut self, previous: &Self, read_ok: bool) {
        if (!read_ok || self.unknown_cost_count != 0 || self.analytics_lagging)
            && previous.total > self.total
        {
            self.total = previous.total;
            self.known_cost_count = previous.known_cost_count;
        }
    }
}

#[derive(Debug, Clone)]
struct Snapshot {
    observed_at_ms: i64,
    calibration_at_ms: Option<i64>,
    stats: StatsTotal,
    read_ok: bool,
    read_reason: Option<TotalIncompleteReason>,
}

#[derive(Default)]
struct CacheEntry {
    snapshot: Option<Snapshot>,
    failed: bool,
    last_attempt: Option<Instant>,
    refreshing: bool,
}

static CACHE: LazyLock<Mutex<HashMap<String, CacheEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static COVERAGE_CACHE: LazyLock<Mutex<Option<(Instant, Option<i64>)>>> =
    LazyLock::new(|| Mutex::new(None));

fn active_calibration(rule: &AccountRule, now_ms: i64) -> Option<&TotalCalibration> {
    rule.total_calibration
        .as_ref()
        .filter(|value| value.active_at(now_ms))
}

fn push_reason(list: &mut Vec<TotalIncompleteReason>, reason: TotalIncompleteReason) {
    if !list.contains(&reason) {
        list.push(reason);
    }
}

fn view(
    rule: &AccountRule,
    entry: Option<&CacheEntry>,
    now_ms: i64,
    max_age_seconds: u64,
) -> TotalUsage {
    let calibration = active_calibration(rule, now_ms);
    let baseline = calibration.and_then(|value| Usd::limit(&value.amount_usd));
    let mut result = TotalUsage {
        limit_usd: rule.total_limit_usd.clone(),
        used_usd: baseline.map(Usd::text),
        remaining_usd: None,
        status: TotalStatus::Disabled,
        complete: false,
        incomplete_reasons: Vec::new(),
        known_cost_count: 0,
        unknown_cost_count: 0,
        ledger_used_usd: None,
        post_calibration_used_usd: None,
        calibration: calibration.cloned(),
        observed_at_ms: None,
        coverage_start_ms: None,
        currency: "USD",
    };
    let Some(limit) = rule.total_limit_usd.as_deref().and_then(Usd::limit) else {
        return result;
    };
    result.limit_usd = Some(limit.text());
    result.status = TotalStatus::Unknown;
    let mut used = baseline;
    let mut stale = false;
    if rule
        .total_calibration
        .as_ref()
        .is_some_and(|cal| !cal.active_at(now_ms))
    {
        push_reason(
            &mut result.incomplete_reasons,
            TotalIncompleteReason::CalibrationChanged,
        );
    } else if let Some((entry, snapshot)) =
        entry.and_then(|entry| entry.snapshot.as_ref().map(|snapshot| (entry, snapshot)))
    {
        let cutover = calibration.map(|value| value.at_ms);
        if snapshot.observed_at_ms > now_ms {
            push_reason(
                &mut result.incomplete_reasons,
                TotalIncompleteReason::ObservationStale,
            );
            stale = true;
        } else if cutover != snapshot.calibration_at_ms {
            push_reason(
                &mut result.incomplete_reasons,
                TotalIncompleteReason::CalibrationChanged,
            );
        } else {
            result.observed_at_ms = Some(snapshot.observed_at_ms);
            result.coverage_start_ms = snapshot.stats.coverage_start_ms;
            result.known_cost_count = snapshot.stats.known_cost_count;
            result.unknown_cost_count = snapshot.stats.unknown_cost_count;
            if let Some(base) = baseline {
                result.post_calibration_used_usd =
                    snapshot.stats.known_amount(snapshot.read_ok).map(Usd::text);
                used = Some(base.checked_add(snapshot.stats.total).unwrap_or_else(|| {
                    push_reason(
                        &mut result.incomplete_reasons,
                        TotalIncompleteReason::UnsupportedCost,
                    );
                    base.max(snapshot.stats.total)
                }));
            } else {
                let amount = snapshot.stats.known_amount(snapshot.read_ok);
                result.ledger_used_usd = amount.map(Usd::text);
                used = amount;
            }
            if snapshot.stats.unpriced {
                push_reason(
                    &mut result.incomplete_reasons,
                    TotalIncompleteReason::UnpricedRecords,
                );
            }
            if snapshot.stats.unsupported {
                push_reason(
                    &mut result.incomplete_reasons,
                    TotalIncompleteReason::UnsupportedCost,
                );
            }
            if snapshot.stats.analytics_lagging {
                push_reason(
                    &mut result.incomplete_reasons,
                    TotalIncompleteReason::AnalyticsLagging,
                );
            }
            if snapshot.stats.range_truncated {
                push_reason(
                    &mut result.incomplete_reasons,
                    TotalIncompleteReason::RangeTruncated,
                );
            }
            if let Some(reason) = snapshot.read_reason {
                push_reason(&mut result.incomplete_reasons, reason);
            }
            if entry.failed {
                push_reason(
                    &mut result.incomplete_reasons,
                    TotalIncompleteReason::ReadTimeout,
                );
            }
            let max_age_ms = max_age_seconds.saturating_mul(1_000).min(i64::MAX as u64) as i64;
            stale = now_ms.saturating_sub(snapshot.observed_at_ms) > max_age_ms;
            if stale {
                push_reason(
                    &mut result.incomplete_reasons,
                    TotalIncompleteReason::ObservationStale,
                );
            }
            result.complete = snapshot.read_ok && result.incomplete_reasons.is_empty();
        }
    } else {
        push_reason(
            &mut result.incomplete_reasons,
            if entry.is_some_and(|entry| entry.failed) {
                TotalIncompleteReason::ReadTimeout
            } else {
                TotalIncompleteReason::NotObserved
            },
        );
    }
    result.used_usd = used.map(Usd::text);
    result.status = if limit == Usd::default() || used.is_some_and(|used| used >= limit) {
        TotalStatus::Reached
    } else if stale {
        TotalStatus::Stale
    } else if result.complete {
        TotalStatus::Ready
    } else {
        TotalStatus::Unknown
    };
    if result.complete || result.excluded() {
        result.remaining_usd = used.map(|used| limit.remaining(used).text());
        if limit == Usd::default() {
            result.remaining_usd = Some("0".into());
        }
    }
    result
}

/// 调度只读取有界内存缓存，绝不在请求路径阻塞等待统计查询。
pub fn total_usage(rule: &AccountRule, now_ms: i64, max_age_seconds: u64) -> TotalUsage {
    match CACHE.lock() {
        Ok(cache) => view(rule, cache.get(&rule.account_id), now_ms, max_age_seconds),
        Err(_) => view(rule, None, now_ms, max_age_seconds),
    }
}

fn stats_query(account_id: &str, start_ms: i64, end_ms: i64) -> QueryUsageStatistics {
    QueryUsageStatistics {
        filter: UsageReadFilter {
            records: UsageRecordFilter {
                start_ms,
                end_ms,
                provider: None,
                account_ref: Some(account_id.to_owned()),
                model: None,
                client_key_ref: None,
            },
            routing_group_ref: None,
        },
        group_by: UsageGrouping::Model,
        batch_size: Some(1),
    }
}

async fn collect_total<F, Fut>(
    account_id: &str,
    observed_at_ms: i64,
    calibration_at_ms: Option<i64>,
    cached_coverage: Option<Option<i64>>,
    deadline: tokio::time::Instant,
    mut fetch: F,
) -> Result<(Snapshot, Option<Option<i64>>), PluginFault>
where
    F: FnMut(QueryUsageStatistics) -> Fut,
    Fut: Future<Output = Result<UsageReadBatch, PluginFault>>,
{
    let end_ms = observed_at_ms.saturating_add(1);
    let min_start = observed_at_ms.saturating_sub(MAX_LOOKBACK_MS).max(0);
    if let Some(at_ms) = calibration_at_ms {
        let start_ms = at_ms.max(min_start);
        let truncated = start_ms > at_ms;
        if start_ms >= end_ms {
            return Ok((
                Snapshot {
                    observed_at_ms,
                    calibration_at_ms,
                    stats: StatsTotal::default(),
                    read_ok: false,
                    read_reason: Some(TotalIncompleteReason::CalibrationChanged),
                },
                None,
            ));
        }
        return match tokio::time::timeout_at(
            deadline,
            fetch(stats_query(account_id, start_ms, end_ms)),
        )
        .await
        {
            Ok(Ok(batch)) => {
                let coverage = batch
                    .observation
                    .analytics
                    .as_ref()
                    .map(|a| a.coverage_start_ms);
                Ok((
                    Snapshot {
                        observed_at_ms,
                        calibration_at_ms,
                        stats: StatsTotal::from_batch(&batch, truncated),
                        read_ok: true,
                        read_reason: None,
                    },
                    coverage,
                ))
            }
            Ok(Err(fault)) if fault.code == ErrorCode::Cancelled => Err(fault),
            Ok(Err(_)) => Ok((
                Snapshot {
                    observed_at_ms,
                    calibration_at_ms,
                    stats: StatsTotal::default(),
                    read_ok: false,
                    read_reason: Some(TotalIncompleteReason::ReadFailed),
                },
                None,
            )),
            Err(_) => Ok((
                Snapshot {
                    observed_at_ms,
                    calibration_at_ms,
                    stats: StatsTotal::default(),
                    read_ok: false,
                    read_reason: Some(TotalIncompleteReason::ReadTimeout),
                },
                None,
            )),
        };
    }

    // 未设置手工校准时，利用宿主返回的 analytics.coverage_start_ms 确定最小有效查询起点，
    // 避免把 1970-01-01 传给 Postgres generate_series 导致展开数百万个空白时间桶。
    let probe_start = observed_at_ms.saturating_sub(PROBE_WINDOW_MS).max(0);
    let planned = match cached_coverage {
        Some(Some(cov)) if cov < probe_start => {
            let clamped = cov.max(min_start);
            Some((clamped, clamped > cov))
        }
        _ => None,
    };
    let (first_start, first_truncated) = planned.unwrap_or((probe_start, false));
    let first_batch = match tokio::time::timeout_at(
        deadline,
        fetch(stats_query(account_id, first_start, end_ms)),
    )
    .await
    {
        Ok(Ok(batch)) => batch,
        Ok(Err(fault)) if fault.code == ErrorCode::Cancelled => return Err(fault),
        Ok(Err(_)) => {
            return Ok((
                Snapshot {
                    observed_at_ms,
                    calibration_at_ms: None,
                    stats: StatsTotal::default(),
                    read_ok: false,
                    read_reason: Some(TotalIncompleteReason::ReadFailed),
                },
                None,
            ));
        }
        Err(_) => {
            return Ok((
                Snapshot {
                    observed_at_ms,
                    calibration_at_ms: None,
                    stats: StatsTotal::default(),
                    read_ok: false,
                    read_reason: Some(TotalIncompleteReason::ReadTimeout),
                },
                None,
            ));
        }
    };
    let observed_coverage = first_batch
        .observation
        .analytics
        .as_ref()
        .map(|a| a.coverage_start_ms);
    if let Some(Some(cov)) = observed_coverage {
        let desired_start = cov.max(min_start);
        if desired_start < first_start {
            let truncated = desired_start > cov;
            return match tokio::time::timeout_at(
                deadline,
                fetch(stats_query(account_id, desired_start, end_ms)),
            )
            .await
            {
                Ok(Ok(full_batch)) => Ok((
                    Snapshot {
                        observed_at_ms,
                        calibration_at_ms: None,
                        stats: StatsTotal::from_batch(&full_batch, truncated),
                        read_ok: true,
                        read_reason: None,
                    },
                    Some(Some(cov)),
                )),
                Ok(Err(fault)) if fault.code == ErrorCode::Cancelled => Err(fault),
                Ok(Err(_)) => Ok((
                    Snapshot {
                        observed_at_ms,
                        calibration_at_ms: None,
                        stats: StatsTotal::from_batch(&first_batch, false),
                        read_ok: false,
                        read_reason: Some(TotalIncompleteReason::ReadFailed),
                    },
                    Some(Some(cov)),
                )),
                Err(_) => Ok((
                    Snapshot {
                        observed_at_ms,
                        calibration_at_ms: None,
                        stats: StatsTotal::from_batch(&first_batch, false),
                        read_ok: false,
                        read_reason: Some(TotalIncompleteReason::ReadTimeout),
                    },
                    Some(Some(cov)),
                )),
            };
        }
    }
    Ok((
        Snapshot {
            observed_at_ms,
            calibration_at_ms: None,
            stats: StatsTotal::from_batch(&first_batch, first_truncated),
            read_ok: true,
            read_reason: None,
        },
        observed_coverage,
    ))
}

struct RefreshLease {
    account_id: String,
    completed: bool,
}

impl RefreshLease {
    fn begin(account_id: &str) -> Option<Self> {
        let mut cache = CACHE.lock().ok()?;
        if !cache.contains_key(account_id) && cache.len() >= MAX_CACHE_ACCOUNTS {
            return None;
        }
        let entry = cache.entry(account_id.to_owned()).or_default();
        if entry.refreshing
            || entry
                .last_attempt
                .is_some_and(|at| at.elapsed() < MIN_REFRESH_INTERVAL)
        {
            return None;
        }
        entry.refreshing = true;
        entry.last_attempt = Some(Instant::now());
        Some(Self {
            account_id: account_id.to_owned(),
            completed: false,
        })
    }

    fn finish(mut self, snapshot: Option<Snapshot>) {
        if let Ok(mut cache) = CACHE.lock() {
            if let Some(entry) = cache.get_mut(&self.account_id) {
                entry.failed = snapshot.is_none();
                if let Some(mut snapshot) = snapshot {
                    if let Some(previous) = entry.snapshot.as_ref() {
                        if previous.calibration_at_ms == snapshot.calibration_at_ms
                            && previous.observed_at_ms <= snapshot.observed_at_ms
                        {
                            snapshot
                                .stats
                                .retain_known_lower_bound(&previous.stats, snapshot.read_ok);
                        }
                    }
                    entry.snapshot = Some(snapshot);
                }
                entry.refreshing = false;
            }
        }
        self.completed = true;
    }
}

impl Drop for RefreshLease {
    fn drop(&mut self) {
        if !self.completed {
            if let Ok(mut cache) = CACHE.lock() {
                if let Some(entry) = cache.get_mut(&self.account_id) {
                    entry.failed = true;
                    entry.refreshing = false;
                }
            }
        }
    }
}

async fn fetch_first_statistics_batch(
    host: &HostClient,
    query: QueryUsageStatistics,
) -> Result<UsageReadBatch, PluginFault> {
    let mut reader = host.query_usage_statistics(query).await?;
    let batch = reader.next_batch().await;
    let _ = reader.close().await;
    match batch? {
        Some(batch) => Ok(batch),
        None => Err(PluginFault::new(
            ErrorCode::Fault,
            "total usage statistics returned no batch",
        )),
    }
}

pub async fn refresh_total_usage(
    host: &HostClient,
    rule: &AccountRule,
    now_ms: i64,
) -> Result<(), PluginFault> {
    if rule.total_limit_usd.is_none() {
        return Ok(());
    }
    let Some(lease) = RefreshLease::begin(&rule.account_id) else {
        return Ok(());
    };
    let cutover = active_calibration(rule, now_ms).map(|value| value.at_ms);
    let cached_coverage = COVERAGE_CACHE
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().copied())
        .filter(|(at, _)| at.elapsed() < COVERAGE_TTL)
        .map(|(_, cov)| cov);
    let deadline = tokio::time::Instant::now() + REFRESH_TIMEOUT;
    let result = collect_total(
        &rule.account_id,
        now_ms,
        cutover,
        cached_coverage,
        deadline,
        |query| super::host_calls::limited(fetch_first_statistics_batch(host, query)),
    )
    .await;
    match result {
        Ok((snapshot, new_coverage)) => {
            if let Some(cov) = new_coverage {
                if let Ok(mut guard) = COVERAGE_CACHE.lock() {
                    *guard = Some((Instant::now(), cov));
                }
            }
            lease.finish(Some(snapshot));
            Ok(())
        }
        Err(fault) => {
            lease.finish(None);
            Err(fault)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_plugin_sdk::call::services::usage::{
        UsageCount, UsageReadAnalytics, UsageReadObservation, UsageStatisticsCost,
        UsageStatisticsCostCoverage, UsageStatisticsMetrics, UsageStatisticsRow,
    };
    use serde_json::json;
    use std::collections::VecDeque;

    const NOW: i64 = 1_800_000_000_000;

    fn rule(limit: Option<&str>, calibration: Option<TotalCalibration>) -> AccountRule {
        let mut rule: AccountRule = serde_json::from_value(json!({
            "accountId": "acct-total",
            "fiveHourLimitPercent": null,
            "weeklyLimitPercent": null,
            "totalLimitUsd": limit,
        }))
        .unwrap();
        rule.total_calibration = calibration;
        rule
    }

    fn batch(
        usd: Option<&str>,
        known: u64,
        unknown: u64,
        coverage_start_ms: Option<i64>,
        state: &str,
    ) -> UsageReadBatch {
        let costs = usd
            .map(|amount| {
                vec![UsageStatisticsCost {
                    currency: "USD".into(),
                    amount: amount.into(),
                    native_amount: Some(amount.into()),
                    contribution_amount: None,
                }]
            })
            .unwrap_or_default();
        UsageReadBatch {
            observation: UsageReadObservation {
                generated_at_ms: NOW,
                analytics: Some(UsageReadAnalytics {
                    coverage_start_ms,
                    coverage_end_ms: Some(NOW),
                    lag_seconds: 0,
                    state: state.into(),
                    generation: 1,
                }),
                total_groups: Some(UsageCount(1)),
            },
            items: vec![UsageReadItem::Statistics(Box::new(UsageStatisticsRow {
                group: None,
                metrics: UsageStatisticsMetrics {
                    cost_coverage: UsageStatisticsCostCoverage {
                        provider_reported: UsageCount(0),
                        calculated: UsageCount(known),
                        unavailable: UsageCount(unknown),
                    },
                    costs,
                    ..UsageStatisticsMetrics::default()
                },
            }))],
            complete: true,
        }
    }

    fn deadline() -> tokio::time::Instant {
        tokio::time::Instant::now() + REFRESH_TIMEOUT
    }

    #[tokio::test]
    async fn uncalibrated_total_discovers_coverage_start_and_enforces_limit() {
        let earliest = NOW - 30 * 86_400_000;
        let mut seen = Vec::new();
        let mut replies = VecDeque::from([
            Ok(batch(Some("1.50"), 2, 0, Some(earliest), "ready")),
            Ok(batch(Some("49.75"), 80, 0, Some(earliest), "ready")),
        ]);
        let (snapshot, cov) = collect_total("acct-total", NOW, None, None, deadline(), |query| {
            seen.push((query.filter.records.start_ms, query.filter.records.end_ms));
            let reply = replies.pop_front().unwrap();
            async move { reply }
        })
        .await
        .unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0], (NOW - PROBE_WINDOW_MS, NOW + 1));
        assert_eq!(seen[1], (earliest, NOW + 1));
        assert_eq!(cov, Some(Some(earliest)));

        let entry = CacheEntry {
            snapshot: Some(snapshot),
            ..CacheEntry::default()
        };
        let under = view(&rule(Some("50"), None), Some(&entry), NOW, 300);
        assert_eq!(under.status, TotalStatus::Ready);
        assert!(!under.excluded());
        assert_eq!(under.used_usd.as_deref(), Some("49.75"));
        assert_eq!(under.remaining_usd.as_deref(), Some("0.25"));
        assert_eq!(under.ledger_used_usd.as_deref(), Some("49.75"));
        assert_eq!(under.coverage_start_ms, Some(earliest));

        let reached = view(&rule(Some("49.75"), None), Some(&entry), NOW, 300);
        assert_eq!(reached.status, TotalStatus::Reached);
        assert!(reached.excluded());
        assert_eq!(reached.remaining_usd.as_deref(), Some("0"));
    }

    #[tokio::test]
    async fn calibrated_total_queries_from_cutover_and_never_expires_at_midnight() {
        let cal = TotalCalibration::new("35.50", NOW - 10 * 86_400_000).unwrap();
        let mut seen = Vec::new();
        let (snapshot, _) = collect_total(
            "acct-total",
            NOW,
            Some(cal.at_ms),
            None,
            deadline(),
            |query| {
                seen.push((query.filter.records.start_ms, query.filter.records.end_ms));
                async move {
                    Ok(batch(
                        Some("14.50"),
                        12,
                        0,
                        Some(NOW - 100_000_000),
                        "ready",
                    ))
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(seen, vec![(cal.at_ms, NOW + 1)]);
        let entry = CacheEntry {
            snapshot: Some(snapshot),
            ..CacheEntry::default()
        };
        // Even 10 days after calibration, calibration remains active and triggers at 35.50 + 14.50 = 50.
        let usage = view(&rule(Some("50"), Some(cal.clone())), Some(&entry), NOW, 300);
        assert_eq!(usage.status, TotalStatus::Reached);
        assert!(usage.excluded());
        assert_eq!(usage.used_usd.as_deref(), Some("50"));
        assert_eq!(usage.post_calibration_used_usd.as_deref(), Some("14.5"));
        assert_eq!(usage.calibration, Some(cal));
    }

    #[test]
    fn zero_limit_and_baseline_reaching_limit_block_immediately_without_cache() {
        let zero = view(&rule(Some("0"), None), None, NOW, 300);
        assert_eq!(zero.status, TotalStatus::Reached);
        assert!(zero.excluded());

        let cal = TotalCalibration::new("100", NOW - 1000).unwrap();
        let at_limit = view(&rule(Some("100"), Some(cal)), None, NOW, 300);
        assert_eq!(at_limit.status, TotalStatus::Reached);
        assert!(at_limit.excluded());

        let unknown = view(&rule(Some("50"), None), None, NOW, 300);
        assert_eq!(unknown.status, TotalStatus::Unknown);
        assert!(!unknown.excluded());
    }

    #[tokio::test]
    async fn unpriced_or_lagging_analytics_keeps_known_total_without_false_blocking() {
        let (snapshot, _) = collect_total(
            "acct-total",
            NOW,
            None,
            Some(Some(NOW - 1000)),
            deadline(),
            |_| async { Ok(batch(Some("12.25"), 5, 2, Some(NOW - 1000), "lagging")) },
        )
        .await
        .unwrap();
        let entry = CacheEntry {
            snapshot: Some(snapshot),
            ..CacheEntry::default()
        };
        let under = view(&rule(Some("50"), None), Some(&entry), NOW, 300);
        assert_eq!(under.status, TotalStatus::Unknown);
        assert!(!under.excluded());
        assert_eq!(under.used_usd.as_deref(), Some("12.25"));
        assert!(
            under
                .incomplete_reasons
                .contains(&TotalIncompleteReason::UnpricedRecords)
        );
        assert!(
            under
                .incomplete_reasons
                .contains(&TotalIncompleteReason::AnalyticsLagging)
        );

        let reached = view(&rule(Some("10"), None), Some(&entry), NOW, 300);
        assert_eq!(reached.status, TotalStatus::Reached);
        assert!(reached.excluded());
    }
}
