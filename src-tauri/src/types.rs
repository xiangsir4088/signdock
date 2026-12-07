#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    Off,
    Remind,
    Auto,
}

/// 厂商已下线签到功能的产品：
/// 目前只剩 Qoder 不再提供每日签到/领取。
/// 保留适配器与界面入口（显示「已下线」）——万一厂商重启活动，删掉列表里的 id 即可恢复，
/// 不必重写任何签到逻辑。名单里的产品不再参与调度、托盘批量签到与手动执行。
///
/// 灵镜（lingjing）2026-12-07 复验**仍在签到**（每日 6 天一轮、第 6 天 +100 积分神秘礼包，
/// 签到积分仅当天有效、24:00 失效），故不在本名单里。
/// 秒哒（miaoda）同样**仍在发放**（2026-12-07 复验）：每月前 7 天各发一次 100 秒点，
/// 之后当月不再发放、未用完的秒点月底清零 —— 这是规则，不是故障，也不在本名单里。
pub const DISCONTINUED: [&str; 1] = ["qoder"];

pub fn is_discontinued(product_id: &str) -> bool {
    DISCONTINUED.contains(&product_id)
}

/// 出厂重试策略：临时网络失败后补试 2 次、间隔 5 分钟（与原调度循环里写死的值一致）。
pub const DEFAULT_RETRY_TIMES: u32 = 2;
pub const DEFAULT_RETRY_INTERVAL_MIN: u32 = 5;

/// 产品配置：调度与界面共用的唯一视图。凭证刻意不在此列——各适配器自己取凭据（读本机登录态、
/// 官方 OAuth，或 SignDock 自有封存文件），手工粘贴 token 这条路径已整体删除。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProductConfig {
    pub product_id: String,
    pub mode: Mode,
    pub time_of_day: String, // "HH:MM"
    pub retry_times: u32,
    pub retry_interval_min: u32,
}

impl ProductConfig {
    /// 测试与兜底用的最小配置：其余字段取出厂值。
    pub fn base(product_id: &str, mode: Mode, time_of_day: &str) -> Self {
        ProductConfig {
            product_id: product_id.into(),
            mode,
            time_of_day: time_of_day.into(),
            retry_times: DEFAULT_RETRY_TIMES,
            retry_interval_min: DEFAULT_RETRY_INTERVAL_MIN,
        }
    }
}

/// 「临时失败」的落库 outcome：这类失败不等于今天已经处理完，调度器可按重试设置补试。
pub const OUTCOME_RETRYABLE: &str = "retryable";
/// 「今日窗口未开」的落库 outcome：同样不等于处理完了，但它不是失败，
/// 所以只按重试间隔回头再看，**不消耗补偿额度**。
pub const OUTCOME_WINDOW_PENDING: &str = "windowPending";

/// 今日执行摘要：调度器据此决定「今天还要不要再跑一次」。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TodaySummary {
    pub last_at: Option<i64>,
    pub last_outcome: Option<String>,
    pub retry_failures: u32,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRow {
    pub id: i64,
    pub product_id: String,
    pub at: String,      // RFC3339
    pub outcome: String, // "success" | "alreadySigned" | "windowPending" | "reminded" | "needManual" | "retryable" | "failed"
    pub detail: String,
}
