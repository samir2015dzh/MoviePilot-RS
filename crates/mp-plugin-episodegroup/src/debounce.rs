//! 同一部剧的连续入库合并成一次（Python `_MediaDebounce`）。
//!
//! 只记状态，不计时：什么时候再来看由调用方按返回的时长安排。

use std::collections::HashMap;
use std::time::Duration;

use tokio::time::Instant;

struct Entry<T> {
    payload: T,
    deadline: Instant,
    first: Instant,
    running: bool,
    /// 执行期间又有新的入库。
    dirty: bool,
}

/// 到点查看的结果。
#[derive(Debug, PartialEq, Eq)]
pub enum Due<T> {
    /// 该执行了，已标记为执行中。
    Run(T),
    /// 期间又有新的入库，再等这么久。
    Wait(Duration),
    /// 没有待执行的，或者正在执行。
    Nothing,
}

/// 各部剧的待执行状态。
pub struct Debounce<T> {
    delay: Duration,
    max_wait: Duration,
    entries: HashMap<String, Entry<T>>,
}

impl<T: Clone> Debounce<T> {
    /// `delay` 是最后一次入库之后等多久，`max_wait` 是从第一次入库算起最多等多久。
    #[must_use]
    pub fn new(delay: Duration, max_wait: Duration) -> Self {
        Self {
            delay,
            max_wait: max_wait.max(delay),
            entries: HashMap::new(),
        }
    }

    /// 登记一次入库，只留最后一次的内容；返回真时调用方要安排在 `delay` 之后查看。
    pub fn submit(&mut self, key: &str, payload: T, now: Instant) -> bool {
        let deadline = now + self.delay;
        let Some(entry) = self.entries.get_mut(key) else {
            let entry = Entry {
                payload,
                deadline,
                first: now,
                running: false,
                dirty: false,
            };
            self.entries.insert(key.to_owned(), entry);
            return true;
        };
        entry.payload = payload;
        if entry.running {
            entry.dirty = true;
        } else {
            entry.deadline = deadline;
        }
        false
    }

    /// 到点查看：最后一次入库之后已等够，或者从第一次入库算起已等到上限，就该执行。
    pub fn due(&mut self, key: &str, now: Instant) -> Due<T> {
        let Some(entry) = self.entries.get_mut(key).filter(|entry| !entry.running) else {
            return Due::Nothing;
        };
        let until = entry.deadline.min(entry.first + self.max_wait);
        if now < until {
            return Due::Wait(until - now);
        }
        entry.running = true;
        entry.dirty = false;
        Due::Run(entry.payload.clone())
    }

    /// 执行完毕；期间有新的入库时重新计时并返回真，调用方要再安排一次。
    pub fn finish(&mut self, key: &str, now: Instant) -> bool {
        let Some(entry) = self.entries.get_mut(key) else {
            return false;
        };
        if !entry.dirty {
            self.entries.remove(key);
            return false;
        }
        entry.running = false;
        entry.dirty = false;
        entry.first = now;
        entry.deadline = now + self.delay;
        true
    }

    /// 丢掉一部剧的状态。
    pub fn discard(&mut self, key: &str) {
        self.entries.remove(key);
    }

    /// 还没有执行的。
    pub fn waiting(&self) -> impl Iterator<Item = &T> {
        let waiting = self.entries.values();
        waiting
            .filter(|entry| !entry.running || entry.dirty)
            .map(|entry| &entry.payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    const DELAY: Duration = Duration::from_mins(2);
    const MAX: Duration = Duration::from_mins(10);

    fn at(start: Instant, seconds: u64) -> Instant {
        start + Duration::from_secs(seconds)
    }

    #[tokio::test]
    async fn events_in_the_window_run_once_with_the_last_payload() {
        let start = Instant::now();
        let mut debounce = Debounce::new(DELAY, MAX);
        assert!(debounce.submit("a", 1, start));
        assert!(!debounce.submit("a", 2, at(start, 100)));
        assert!(debounce.submit("b", 9, at(start, 100)));
        let wait = Duration::from_secs(100);
        assert_eq!(debounce.due("a", at(start, 120)), Due::Wait(wait));
        assert_eq!(debounce.due("a", at(start, 220)), Due::Run(2));
        assert_eq!(debounce.due("a", at(start, 400)), Due::Nothing);
        assert!(!debounce.finish("a", at(start, 400)));
        assert_eq!(debounce.due("a", at(start, 900)), Due::Nothing);
        assert_eq!(debounce.waiting().collect::<Vec<_>>(), [&9]);
        assert!(debounce.submit("a", 3, at(start, 900)));
    }

    #[tokio::test]
    async fn a_steady_stream_runs_at_the_limit() {
        let start = Instant::now();
        let mut debounce = Debounce::new(DELAY, MAX);
        for step in 0..=9 {
            debounce.submit("a", step, at(start, step * 60));
        }
        let wait = Duration::from_mins(1);
        assert_eq!(debounce.due("a", at(start, 540)), Due::Wait(wait));
        assert_eq!(debounce.due("a", at(start, 600)), Due::Run(9));
    }

    #[tokio::test]
    async fn events_during_a_run_get_another_run() {
        let start = Instant::now();
        let mut debounce = Debounce::new(DELAY, MAX);
        debounce.submit("a", 1, start);
        assert_eq!(debounce.due("a", at(start, 120)), Due::Run(1));
        assert!(!debounce.submit("a", 2, at(start, 130)));
        assert_eq!(debounce.due("a", at(start, 700)), Due::Nothing);
        assert!(debounce.finish("a", at(start, 800)));
        assert_eq!(debounce.due("a", at(start, 800)), Due::Wait(DELAY));
        assert_eq!(debounce.due("a", at(start, 920)), Due::Run(2));
        assert!(!debounce.finish("a", at(start, 930)));
        debounce.submit("a", 3, at(start, 930));
        debounce.discard("a");
        assert_eq!(debounce.due("a", at(start, 9999)), Due::Nothing);
    }

    /// 与原插件逐步对拍：`contracts/episode_group/config.json` 的 `debounce`。
    #[tokio::test]
    async fn traces_match_python() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/episode_group/config.json"
        );
        let text = std::fs::read_to_string(path).unwrap();
        let document: Value = serde_json::from_str(&text).unwrap();
        let start = Instant::now();
        for trace in document["debounce"].as_array().unwrap() {
            let mut debounce = Debounce::new(DELAY, MAX);
            let actions = trace["actions"].as_array().unwrap();
            for (at_step, action) in actions.iter().enumerate() {
                let now = at(start, action[1].as_u64().unwrap());
                let result = match action[0].as_str().unwrap() {
                    "submit" => debounce.submit("a", action[2].clone(), now).into(),
                    "finish" => debounce.finish("a", now).into(),
                    "due" => match debounce.due("a", now) {
                        Due::Run(payload) => payload,
                        Due::Wait(_) | Due::Nothing => Value::Null,
                    },
                    _ => {
                        debounce.discard("a");
                        Value::Null
                    }
                };
                let place = format!("{} 第 {at_step} 步", trace["name"]);
                assert_eq!(result, trace["results"][at_step], "{place}");
            }
        }
    }
}
