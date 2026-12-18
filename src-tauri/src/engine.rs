use crate::adapter::doubao;
use crate::adapter::{AdapterError, ProductAdapter, SignOutcome, SignStatus};
use crate::notify::Notifier;
#[cfg(test)]
use crate::notify::RecordingNotifier;
use crate::store::Store;
use crate::types::{Mode, ProductConfig, OUTCOME_RETRYABLE, OUTCOME_WINDOW_PENDING};

#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RunResult {
    Skipped,
    AlreadySigned,
    Success(String),
    Reminded,
    NeedManual(String),
    Failed(String),
    /// 临时性网络错误：调度器会按产品的重试设置补试；落库 outcome 记为 "retryable"。
    FailedRetryable(String),
    /// 滚动窗口产品的今日窗口还没开（看到的已领属于上一轮）：等一会再看，不算今天处理完。
    WindowPending,
}

fn notify_both(n: &dyn Notifier, product_id: &str, body: &str) {
    n.notify(&format!("SignDock · {product_id}"), body);
}

/// 按产品的「执行中」标记。调度 tick、托盘「签到（全部）」、界面「立即执行一次」三路触发
/// 互不隶属，同一产品并发跑会互踩（重复签到、重复通知）。用原子标记而不是异步 Mutex：
/// 取不到就走开（下一轮再看），绝不排队，也就绝不把别的产品堵在一个挂死的请求后面。
pub struct RunLocks {
    slots: Vec<(&'static str, std::sync::Arc<std::sync::atomic::AtomicBool>)>,
}

/// 持有即代表该产品正在执行；Drop 复位标记。
pub struct RunGuard {
    flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        self.flag.store(false, std::sync::atomic::Ordering::Release);
    }
}

impl RunLocks {
    pub fn new(ids: &[&'static str]) -> Self {
        Self {
            slots: ids
                .iter()
                .map(|id| {
                    (
                        *id,
                        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    )
                })
                .collect(),
        }
    }

    /// 取执行权；None=该产品正在执行（调用方本轮跳过，绝不排队）。
    /// 没有槽位的 id 拿到的是只属于自己的标记：永远可执行，不会因为查不到而被静默跳过。
    pub fn acquire(&self, id: &str) -> Option<RunGuard> {
        let flag = self
            .slots
            .iter()
            .find(|(name, _)| *name == id)
            .map(|(_, f)| f.clone())
            .unwrap_or_else(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
        flag.compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .ok()
        .map(|_| RunGuard { flag })
    }
}

pub async fn run_once(
    adapter: &dyn ProductAdapter,
    cfg: &ProductConfig,
    store: &Store,
    notifier: &dyn Notifier,
) -> RunResult {
    let id = cfg.product_id.as_str();
    if cfg.mode == Mode::Off {
        return RunResult::Skipped;
    }
    // 豆包多账号：自动调度也要逐个 profile 签到（两个账号都要签）。
    // 单账号的 run_once 只认「活跃」profile，改走多账号路径。
    if id == "doubao" {
        return run_once_doubao(cfg, store, notifier).await;
    }
    let status = match adapter.query_sign_status().await {
        Ok(s) => s,
        Err(e) => {
            let msg = e.to_string();
            notify_both(notifier, id, &format!("查询签到状态失败：{msg}"));
            // 仅 Http 临时错误可重试；AuthExpired/SchemaChanged 重试无意义。
            // 落库 outcome 也要区分：retryable 不算「今天处理过了」，调度器还会补试。
            store.record_run(id, retry_outcome(&e), &msg).ok();
            return match e {
                AdapterError::Http(_) => RunResult::FailedRetryable(msg),
                _ => RunResult::Failed(msg),
            };
        }
    };
    if status == SignStatus::SignedToday {
        store.record_run(id, "alreadySigned", "今日已签到").ok();
        return RunResult::AlreadySigned;
    }
    if status == SignStatus::WindowPending {
        // 不通知：窗口没开不是用户该管的事；落库非终态：到点以后调度器还会来看一次
        store
            .record_run(id, OUTCOME_WINDOW_PENDING, "今日窗口尚未开启")
            .ok();
        return RunResult::WindowPending;
    }
    if status == SignStatus::Unknown {
        // 读不懂的状态绝不盲发请求（活动可能压根没开），通知一次后按终态收着
        let msg = "签到状态未知（活动可能未开始或已下线），已跳过本次执行";
        notify_both(notifier, id, msg);
        store.record_run(id, "needManual", msg).ok();
        return RunResult::NeedManual(msg.into());
    }
    if cfg.mode == Mode::Remind {
        notify_both(notifier, id, "该签到了（今日未签到）");
        store.record_run(id, "reminded", "提醒已发出").ok();
        return RunResult::Reminded;
    }
    match adapter.sign_in().await {
        Ok(SignOutcome::Success(detail)) => {
            notify_both(notifier, id, &format!("签到成功 {detail}"));
            store.record_run(id, "success", &detail).ok();
            RunResult::Success(detail)
        }
        Ok(SignOutcome::AlreadySigned) => {
            store.record_run(id, "alreadySigned", "今日已签到").ok();
            RunResult::AlreadySigned
        }
        Ok(SignOutcome::NeedManual(msg)) => {
            notify_both(notifier, id, &msg);
            store.record_run(id, "needManual", &msg).ok();
            RunResult::NeedManual(msg)
        }
        Ok(SignOutcome::Failed(msg)) => {
            notify_both(notifier, id, &format!("签到失败：{msg}"));
            store.record_run(id, "failed", &msg).ok();
            RunResult::Failed(msg)
        }
        Err(e) => {
            let msg = e.to_string();
            notify_both(notifier, id, &format!("签到失败：{msg}"));
            store.record_run(id, retry_outcome(&e), &msg).ok();
            // 同上：仅 Http 临时错误可重试。
            match e {
                AdapterError::Http(_) => RunResult::FailedRetryable(msg),
                _ => RunResult::Failed(msg),
            }
        }
    }
}

/// 豆包多账号签到（自动调度路径）：枚举所有 profile，逐个签到，结果合并为一行。
/// 与 `commands::db_sign_all` 同源，只是把结果归一化成单产品的 RunResult 落库/通知。
async fn run_once_doubao(
    cfg: &ProductConfig,
    store: &Store,
    notifier: &dyn Notifier,
) -> RunResult {
    let id = "doubao";
    if cfg.mode == Mode::Remind {
        // 只提醒：不执行签到，仅提示今日有账号未签
        notify_both(notifier, id, "该签到了（今日未签到）");
        store.record_run(id, "reminded", "提醒已发出").ok();
        return RunResult::Reminded;
    }
    let Some(dir) = doubao::doubao_user_data_dir() else {
        let msg = "无法定位豆包数据目录".to_string();
        store.record_run(id, "failed", &msg).ok();
        return RunResult::Failed(msg);
    };
    // 先查状态：全部账号都已签则直接收尾（不盲发签到请求）
    let views = doubao::query_all_accounts(&dir, doubao::PROD_BASE).await;
    let account_views = views.iter().filter(|v| v.status == "signed" || v.status == "notSigned").count();
    if account_views > 0 && views.iter().all(|v| v.status == "signed") {
        store.record_run(id, "alreadySigned", "所有豆包账号今日均已签").ok();
        return RunResult::AlreadySigned;
    }
    let results = doubao::sign_all_accounts(&dir, doubao::PROD_BASE).await;
    let success: Vec<&doubao::DbAccountResult> =
        results.iter().filter(|r| r.outcome == "success").collect();
    let already: Vec<&doubao::DbAccountResult> =
        results.iter().filter(|r| r.outcome == "alreadySigned").collect();
    let need_manual: Vec<&doubao::DbAccountResult> =
        results.iter().filter(|r| r.outcome == "needManual").collect();
    let failed: Vec<&doubao::DbAccountResult> =
        results.iter().filter(|r| r.outcome == "failed").collect();
    let skipped: Vec<&doubao::DbAccountResult> =
        results.iter().filter(|r| r.outcome == "skipped").collect();

    let fmt = |rs: &[&doubao::DbAccountResult]| {
        rs.iter()
            .map(|r| format!("{} {}", r.label, r.detail))
            .collect::<Vec<_>>()
            .join("；")
    };

    // 2026-12-18：豆包签到接口已签名门控（a_bogus+msToken），无签名 POST 必返
    // code=710010702「系统错误」；官方客户端也要在任务中心手动点「每日签到」（用户实测）。
    // 未签账号被 sign_all_accounts 归一为 needManual：这里改成提醒而非误报 failed，
    // 并附上任务中心地址；用户点完由 records 回查自动确认（上面的 query 已覆盖）。
    if !need_manual.is_empty() && success.is_empty() {
        if !already.is_empty() {
            // 有账号今天已签（用户已点过主账号）：其余非活跃账号没签属正常，
            // 手动签到一次只能点当前活跃账号——别再拿「需手动」误催。
            let msg = format!(
                "豆包今日已签 {} 个账号；{} 个非活跃账号未签（切号签到，可忽略）",
                already.len(),
                need_manual.len()
            );
            store.record_run(id, "alreadySigned", &msg).ok();
            return RunResult::AlreadySigned;
        }
        let task_center = format!("{}/chat/task-center", doubao::PROD_BASE);
        let msg = format!(
            "豆包「每日签到」需手动点一下（+200 额度）：请在豆包任务中心点「每日签到」。点完 SignDock 会自动确认。\n{task_center}"
        );
        notify_both(notifier, id, &msg);
        store.record_run(id, "needManual", &msg).ok();
        return RunResult::NeedManual(msg.into());
    }
    let detail = if !success.is_empty() {
        let mut parts = fmt(&success);
        if !already.is_empty() {
            parts.push_str(&format!("；{} 已签", already.len()));
        }
        if !need_manual.is_empty() {
            parts.push_str(&format!("；{} 需手动", need_manual.len()));
        }
        if !failed.is_empty() {
            parts.push_str(&format!("；失败 {}", fmt(&failed)));
        }
        parts
    } else if !failed.is_empty() {
        fmt(&failed)
    } else {
        // 全 skipped：通常是因为客户端在跑把活跃 profile 锁住
        let msg = if skipped.is_empty() {
            "未发现可签到的豆包账号".to_string()
        } else {
            format!("未能读取豆包登录态：{}", fmt(&skipped))
        };
        notify_both(notifier, id, &msg);
        store.record_run(id, "needManual", &msg).ok();
        return RunResult::NeedManual(msg.into());
    };

    if !success.is_empty() {
        notify_both(notifier, id, &format!("签到成功 {detail}"));
        store.record_run(id, "success", &detail).ok();
        RunResult::Success(detail)
    } else {
        let msg = format!("签到失败：{detail}");
        notify_both(notifier, id, &msg);
        store.record_run(id, "failed", &detail).ok();
        RunResult::Failed(detail)
    }
}

/// 落库 outcome：临时网络失败记 retryable（今日尚未「处理完」，调度器还会补试），
/// 凭证失效/接口变更/业务拒绝都记 failed（补试也改变不了结果）。
fn retry_outcome(err: &AdapterError) -> &'static str {
    match err {
        AdapterError::Http(_) => OUTCOME_RETRYABLE,
        _ => "failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::mock::MockAdapter;
    use crate::store::Store;
    use crate::types::{Mode, ProductConfig};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn cfg(mode: Mode) -> ProductConfig {
        ProductConfig::base("workbuddy", mode, "09:00")
    }
    fn store() -> Store {
        Store::in_memory().unwrap()
    }

    #[tokio::test]
    async fn remind_mode_notifies_without_signing() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sign/status"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"signed": false})),
            )
            .mount(&s)
            .await;
        let (n, rec) = RecordingNotifier::new();
        let a = MockAdapter::new("workbuddy", s.uri());
        let store = store();
        let r = run_once(&a, &cfg(Mode::Remind), &store, &n).await;
        assert_eq!(r, RunResult::Reminded);
        assert_eq!(store.runs("workbuddy", 10).unwrap().len(), 1);
        assert_eq!(store.runs("workbuddy", 10).unwrap()[0].outcome, "reminded");
        assert_eq!(rec.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn auto_mode_signs_in_and_records_success() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sign/status"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"signed": false})),
            )
            .mount(&s)
            .await;
        Mock::given(method("POST"))
            .and(path("/sign"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "points": 5})),
            )
            .mount(&s)
            .await;
        let (n, rec) = RecordingNotifier::new();
        let a = MockAdapter::new("workbuddy", s.uri());
        let store = store();
        let r = run_once(&a, &cfg(Mode::Auto), &store, &n).await;
        assert!(matches!(&r, RunResult::Success(d) if d.contains('5')));
        assert_eq!(store.runs("workbuddy", 10).unwrap()[0].outcome, "success");
        assert_eq!(rec.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn signed_today_short_circuits() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sign/status"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"signed": true})),
            )
            .mount(&s)
            .await;
        let (n, _rec) = RecordingNotifier::new();
        let a = MockAdapter::new("workbuddy", s.uri());
        let store = store();
        let r = run_once(&a, &cfg(Mode::Auto), &store, &n).await;
        assert_eq!(r, RunResult::AlreadySigned);
        assert_eq!(store.last_success_at("workbuddy").unwrap(), None); // 已签≠本次成功记录
    }

    /// 临时网络失败落库为 retryable：它不等于「今天已经处理过」，调度器还要按设置补试。
    #[tokio::test]
    async fn http_failure_records_retryable_outcome() {
        let (n, _rec) = RecordingNotifier::new();
        let a = MockAdapter::new("workbuddy", "http://127.0.0.1:1".into());
        let store = store();
        let r = run_once(&a, &cfg(Mode::Auto), &store, &n).await;
        assert!(matches!(r, RunResult::FailedRetryable(_)));
        assert_eq!(
            store.runs("workbuddy", 10).unwrap()[0].outcome,
            OUTCOME_RETRYABLE
        );
    }

    /// 认证/格式类失败重试无意义，仍按终态 failed 落库
    #[tokio::test]
    async fn auth_failure_records_terminal_failed_outcome() {
        let (n, _rec) = RecordingNotifier::new();
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sign/status"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&s)
            .await;
        let a = MockAdapter::new("workbuddy", s.uri());
        let store = store();
        let r = run_once(&a, &cfg(Mode::Auto), &store, &n).await;
        assert!(matches!(r, RunResult::Failed(_)));
        assert_eq!(store.runs("workbuddy", 10).unwrap()[0].outcome, "failed");
    }

    /// 滚动窗口的下一轮还没开：不动手、不打扰，但落库必须是**非终态**——
    /// 落成 alreadySigned/failed 会把当天后面真正到点的执行整天堵死。
    #[tokio::test]
    async fn window_pending_is_silent_and_non_terminal() {
        let (n, rec) = RecordingNotifier::new();
        let s = MockServer::start().await;
        // 只挂 /sign/status：真去 claim 会拿到 404 → SchemaChanged → 断言当场失败
        Mock::given(method("GET"))
            .and(path("/sign/status"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"state": "windowPending"})),
            )
            .mount(&s)
            .await;
        let a = MockAdapter::new("workbuddy", s.uri());
        let store = store();
        let r = run_once(&a, &cfg(Mode::Auto), &store, &n).await;
        assert_eq!(r, RunResult::WindowPending);
        assert_eq!(
            store.runs("workbuddy", 10).unwrap()[0].outcome,
            OUTCOME_WINDOW_PENDING
        );
        assert_eq!(rec.lock().unwrap().len(), 0, "窗口没开不该通知用户");
    }

    /// 仅提醒模式下同理：此刻没有「该签到了」这回事
    #[tokio::test]
    async fn window_pending_does_not_remind() {
        let (n, rec) = RecordingNotifier::new();
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sign/status"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"state": "windowPending"})),
            )
            .mount(&s)
            .await;
        let a = MockAdapter::new("workbuddy", s.uri());
        let r = run_once(&a, &cfg(Mode::Remind), &store(), &n).await;
        assert_eq!(r, RunResult::WindowPending);
        assert_eq!(rec.lock().unwrap().len(), 0);
    }

    /// 状态读不懂（活动没开、接口改了）：绝不盲发 claim，通知一次转人工并落终态，
    /// 免得调度器每分钟去问一个永远不会答的接口。
    #[tokio::test]
    async fn unknown_status_goes_to_manual_without_signing() {
        let (n, rec) = RecordingNotifier::new();
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sign/status"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"state": "unknown"})),
            )
            .mount(&s)
            .await;
        let a = MockAdapter::new("workbuddy", s.uri());
        let store = store();
        let r = run_once(&a, &cfg(Mode::Auto), &store, &n).await;
        assert!(matches!(r, RunResult::NeedManual(_)), "实得 {r:?}");
        assert_eq!(
            store.runs("workbuddy", 10).unwrap()[0].outcome,
            "needManual"
        );
        assert_eq!(rec.lock().unwrap().len(), 1);
    }

    #[test]
    fn run_locks_are_per_product() {
        let locks = RunLocks::new(&["a", "b"]);
        let held = locks.acquire("a").expect("首次应拿到执行权");
        assert!(locks.acquire("a").is_none(), "同一产品不该并发执行");
        assert!(locks.acquire("b").is_some(), "别的产品不该被挡住");
        drop(held);
        assert!(locks.acquire("a").is_some(), "释放后应能再拿");
    }

    /// 没有槽位的产品（例如临时接进来的第四款）照常执行，不因缺锁而被静默跳过
    #[test]
    fn run_locks_let_unknown_product_through() {
        assert!(RunLocks::new(&["a"]).acquire("unknown").is_some());
    }
}
