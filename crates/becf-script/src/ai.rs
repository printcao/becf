//! AI 预算与降频调度。
//!
//! * 每次 AI 决策调用计时，超过软上限（默认 2ms）记录 `ai_budget_exceeded`
//!   日志（带语言名与脚本名），但**不中断**脚本（软上限，避免误杀）。
//! * [`DecisionScheduler`] 提供"每 N 帧决策一次 + 多实体轮转"，默认 N=3，
//!   避免每帧对所有实体跑决策导致主线程卡顿。

use std::time::{Duration, Instant};

/// AI 调用预算监控。
#[derive(Debug)]
pub struct AiBudget {
    /// 软上限（默认 2ms）。
    pub soft_limit: Duration,
    /// 超限记录（`ai_budget_exceeded: ...`）。
    pub warnings: Vec<String>,
    /// 累计超限次数。
    pub exceeded: u64,
}

impl Default for AiBudget {
    fn default() -> Self {
        Self::new(Duration::from_millis(2))
    }
}

impl AiBudget {
    pub fn new(soft_limit: Duration) -> Self {
        AiBudget {
            soft_limit,
            warnings: Vec::new(),
            exceeded: 0,
        }
    }

    /// 记录一次调用耗时；超限时写 warning 并返回 true。
    pub fn record(&mut self, language: &str, script: &str, elapsed: Duration) -> bool {
        if elapsed > self.soft_limit {
            self.exceeded += 1;
            let msg = format!(
                "ai_budget_exceeded: {language} 脚本 {script} 单次决策耗时 {:.2}ms，超过软上限 {:.0}ms",
                elapsed.as_secs_f64() * 1000.0,
                self.soft_limit.as_secs_f64() * 1000.0
            );
            self.warnings.push(msg);
            true
        } else {
            false
        }
    }

    /// 用闭包计时执行一次 AI 调用。
    pub fn time<F: FnOnce() -> T, T>(
        &mut self,
        language: &str,
        script: &str,
        f: F,
    ) -> T {
        let start = Instant::now();
        let result = f();
        self.record(language, script, start.elapsed());
        result
    }
}

/// 决策降频 + 多实体轮转调度器。
#[derive(Debug)]
pub struct DecisionScheduler {
    /// 每 N 帧才允许决策一次（默认 3）。
    pub every_n_frames: u64,
    /// 下一个要轮转的实体下标。
    cursor: usize,
    /// 已运行帧数。
    frame: u64,
}

impl Default for DecisionScheduler {
    fn default() -> Self {
        Self::new(3)
    }
}

impl DecisionScheduler {
    pub fn new(every_n_frames: u64) -> Self {
        DecisionScheduler {
            every_n_frames: every_n_frames.max(1),
            cursor: 0,
            frame: 0,
        }
    }

    /// 帧推进。返回本帧是否为决策帧（frame % N == 0）。
    pub fn tick(&mut self) -> bool {
        self.frame += 1;
        self.frame % self.every_n_frames == 0
    }

    /// 决策帧上轮转取出下一个实体下标；非决策帧返回 None。
    /// `entity_count` 为当前可决策实体数。
    pub fn next_entity(&mut self, entity_count: usize) -> Option<usize> {
        if !self.tick() || entity_count == 0 {
            return None;
        }
        let idx = self.cursor % entity_count;
        self.cursor = (self.cursor + 1) % entity_count;
        Some(idx)
    }

    /// 一次性返回本决策帧要处理的实体（轮转：每次只处理一个，
    /// 若希望每 N 帧批量处理全部实体，用 [`DecisionScheduler::due_all`]）。
    pub fn due_all(&self, entity_count: usize) -> Vec<usize> {
        if self.frame % self.every_n_frames != 0 || entity_count == 0 {
            return Vec::new();
        }
        (0..entity_count).collect()
    }

    pub fn frame_index(&self) -> u64 {
        self.frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_warns_over_soft_limit() {
        let mut b = AiBudget::new(Duration::from_millis(2));
        assert!(!b.record("lua", "hud.lua", Duration::from_micros(500)));
        assert!(b.record("lua", "ai.lua", Duration::from_millis(5)));
        assert_eq!(b.exceeded, 1);
        assert!(b.warnings[0].contains("ai_budget_exceeded"));
        assert!(b.warnings[0].contains("ai.lua"));
    }

    #[test]
    fn scheduler_every_n_and_round_robin() {
        let mut s = DecisionScheduler::new(3);
        // 前两帧不决策
        assert!(s.next_entity(4).is_none());
        assert!(s.next_entity(4).is_none());
        // 第 3 帧取 0
        assert_eq!(s.next_entity(4), Some(0));
        // 之后每 3 帧轮转 1、2、3、0
        assert!(s.next_entity(4).is_none());
        assert!(s.next_entity(4).is_none());
        assert_eq!(s.next_entity(4), Some(1));
        assert!(s.next_entity(4).is_none());
        assert!(s.next_entity(4).is_none());
        assert_eq!(s.next_entity(4), Some(2));
    }

    #[test]
    fn scheduler_zero_entities() {
        let mut s = DecisionScheduler::new(1);
        assert_eq!(s.next_entity(0), None);
    }
}
