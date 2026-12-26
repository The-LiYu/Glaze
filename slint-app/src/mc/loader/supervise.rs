//! loader 的子模块：supervise
//!
//! Forge / NeoForge 安装器的状态判定。纯逻辑：不碰进程、不碰文件，
//! 只吃运行循环观测到的信号，吐出一个状态和一个「要不要杀」的动作。
//!
//! 策略只在这里定一次（[`Policy`]），运行循环（`installer.rs`）只负责喂信号、
//! 照结果做事，免得「多久算没动静」这个阈值散落在好几处。

use std::time::Duration;

/// 安装器在监督期内的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InstallState {
    /// 刚拉起来，还没出第一行
    Starting,
    /// 活着，最近有输出但不在活跃窗口内
    Running,
    /// 活着，最近几秒内有阶段推进
    Active,
    /// 活着，超过一分钟没有任何可观察进展
    Idle,
    /// 活着，超过五分钟没有任何可观察进展。
    /// **这不是失败，也不杀进程**：Forge 装大版本本来就可能跑很久。
    SuspectedHang,
    /// 进程退出了，但没装成功
    Failed,
    /// 用户点了取消
    Cancelled,
    /// 退出码 0，且看到过成功标记
    Completed,
}

impl InstallState {
    /// 日志里用的状态词
    pub(crate) fn word(self) -> &'static str {
        match self {
            InstallState::Starting => "Starting",
            InstallState::Running => "Running",
            InstallState::Active => "Active",
            InstallState::Idle => "Idle",
            InstallState::SuspectedHang => "SuspectedHang",
            InstallState::Failed => "Failed",
            InstallState::Cancelled => "Cancelled",
            InstallState::Completed => "Completed",
        }
    }

    /// 界面上显示的状态中文词
    pub(crate) fn label(self) -> &'static str {
        match self {
            InstallState::Starting => "启动中",
            InstallState::Running => "运行中",
            InstallState::Active => "正在处理",
            InstallState::Idle => "空闲",
            InstallState::SuspectedHang => "疑似无响应",
            InstallState::Failed => "失败",
            InstallState::Cancelled => "已取消",
            InstallState::Completed => "已完成",
        }
    }
}

/// 一次判定的结论。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Verdict {
    pub(crate) state: InstallState,
    /// 要不要结束安装器进程。**只有用户取消才是 true**：
    /// 疑似无响应只是状态和提示，不杀进程、不算失败。
    pub(crate) kill: bool,
}

/// 监督阈值。默认值见 [`Policy::default`]，测试可以改。
#[derive(Clone, Copy, Debug)]
pub(crate) struct Policy {
    /// 多久没有任何可观察进展算「空闲」
    pub(crate) idle_after: Duration,
    /// 多久没有任何可观察进展算「疑似无响应」
    pub(crate) hang_after: Duration,
    /// 最近这么短时间内有过可观察进展算「活跃」
    pub(crate) active_window: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            idle_after: Duration::from_secs(60),
            hang_after: Duration::from_secs(5 * 60),
            active_window: Duration::from_secs(10),
        }
    }
}

/// 一次判定需要的全部输入。
///
/// 这里刻意**没有**「已经跑了多久」：墙钟长不代表出问题，
/// 只有「多久没有可观察进展」才参与判定。
#[derive(Clone, Copy, Debug)]
pub(crate) struct Signals {
    /// 进程已经退出时的退出码是否成功；`None` 表示还没退出
    pub(crate) exit_ok: Option<bool>,
    /// spawn 还没完成
    pub(crate) spawning: bool,
    /// 用户点了取消
    pub(crate) cancelled: bool,
    /// 见到过 `Successfully installed`
    pub(crate) success_seen: bool,
    /// 距离上一次「可观察进展」（阶段推进 / 安装器日志增长）的时长
    pub(crate) since_progress: Duration,
    /// 距离第一行输出的时长；一行都没出过是 `None`
    pub(crate) since_any_output: Option<Duration>,
}

impl Signals {
    /// 「进程还活着」的默认信号
    pub(crate) fn alive(since_progress: Duration) -> Self {
        Self {
            exit_ok: None,
            spawning: false,
            cancelled: false,
            success_seen: false,
            since_progress,
            since_any_output: Some(since_progress),
        }
    }
}

/// 把观测到的信号判成一个状态。
///
/// 判定顺序就是优先级：
/// 1. 用户取消 —— 唯一允许杀进程的情况；
/// 2. 还没 spawn 完 —— Starting；
/// 3. 进程已退出 —— 看退出码和成功标记；
/// 4. 进程还活着 —— 只看多久没进展。
pub(crate) fn classify(s: &Signals, p: &Policy) -> Verdict {
    if s.cancelled {
        return Verdict {
            state: InstallState::Cancelled,
            kill: true,
        };
    }
    if s.spawning {
        return Verdict {
            state: InstallState::Starting,
            kill: false,
        };
    }
    if let Some(ok) = s.exit_ok {
        let state = if ok && s.success_seen {
            InstallState::Completed
        } else {
            InstallState::Failed
        };
        return Verdict { state, kill: false };
    }
    // 还活着：只看「多久没进展」。墙钟再长也不会因为它变成失败。
    if s.since_progress >= p.hang_after {
        // 疑似无响应：不杀、不算失败，只是状态和提示。
        return Verdict {
            state: InstallState::SuspectedHang,
            kill: false,
        };
    }
    if s.since_progress >= p.idle_after {
        return Verdict {
            state: InstallState::Idle,
            kill: false,
        };
    }
    if s.since_any_output.is_none() {
        // 一行都没出过，且还没到空闲阈值：刚起来
        return Verdict {
            state: InstallState::Starting,
            kill: false,
        };
    }
    if s.since_progress <= p.active_window {
        return Verdict {
            state: InstallState::Active,
            kill: false,
        };
    }
    Verdict {
        state: InstallState::Running,
        kill: false,
    }
}
