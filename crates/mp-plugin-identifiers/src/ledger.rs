//! 订阅识别词在全局识别词里的归属：哪些行是插件写的，哪些是所有者早就手写好的。
//!
//! 每个订阅写过什么记在插件数据 `FullIdentifiers` 里（与 Python 版相同）。订阅要写的行全局里已经有了，就不再写，
//! 记进 `HandwrittenIdentifiers`；这些行永远不会被插件移动或删除。

use std::collections::HashSet;

use serde_json::{Map, Value};

use crate::block::is_blank;

/// 写到哪里。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    /// 最前面。
    Top,
    /// 这个订阅原来的位置；原来没有时在最前面。
    Same,
}

/// 订阅写过的行与归属。
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Ledger {
    /// 订阅编号到识别词，写法同 Python 的 `FullIdentifiers`。
    pub(crate) subscriptions: Map<String, Value>,
    /// 订阅也要用、但由所有者手写的行。
    pub(crate) handwritten: Vec<String>,
}

fn strings(value: Option<&Value>) -> impl Iterator<Item = &str> {
    let items = value.and_then(Value::as_array);
    items.into_iter().flatten().filter_map(Value::as_str)
}

impl Ledger {
    /// 从插件数据读出；形状不对的部分当作没有。
    pub(crate) fn new(subscriptions: Option<Value>, handwritten: Option<&Value>) -> Self {
        Self {
            subscriptions: match subscriptions {
                Some(Value::Object(map)) => map,
                _ => Map::new(),
            },
            handwritten: strings(handwritten).map(str::to_owned).collect(),
        }
    }

    /// 订阅上次写的识别词，与 `words` 逐行相同。
    pub(crate) fn unchanged(&self, id: &str, words: &[&str]) -> bool {
        self.subscriptions.contains_key(id)
            && strings(self.subscriptions.get(id)).eq(words.iter().copied())
    }

    /// 全部订阅写的行。
    fn wanted(&self) -> HashSet<&str> {
        self.subscriptions
            .values()
            .flat_map(|words| strings(Some(words)))
            .collect()
    }

    /// 把订阅 `id` 的识别词换成 `words`（空的表示撤下），返回全局识别词有没有变化。
    ///
    /// 只动插件自己写的行；别的订阅还在用的行留着。每行只写一次，空行不写。
    pub(crate) fn assign(
        &mut self,
        list: &mut Vec<Value>,
        id: &str,
        words: &[&str],
        place: Place,
    ) -> bool {
        let before = list.clone();
        let old: Vec<String> = strings(self.subscriptions.get(id))
            .map(str::to_owned)
            .collect();
        // 除了空行和手写的，订阅记录里的都是插件写的。
        let mine: HashSet<String> = self
            .wanted()
            .into_iter()
            .filter(|line| !is_blank(line) && !self.handwritten.iter().any(|own| own == line))
            .map(str::to_owned)
            .collect();
        self.subscriptions.shift_remove(id);
        let shared = self.wanted();

        // 每行只写过一次，也只取回一次；多出来的是所有者后来自己加的。
        let mut taken = HashSet::new();
        let mut index = None;
        let mut rest = Vec::with_capacity(list.len());
        for item in list.drain(..) {
            let line = item.as_str().unwrap_or_default();
            let was = old.iter().any(|word| word == line);
            let again = words.contains(&line);
            let ours = mine.contains(line) && !taken.contains(line);
            if ours && was {
                index.get_or_insert(rest.len());
            }
            if ours && (again || was && !shared.contains(line)) {
                taken.insert(line.to_owned());
            } else {
                rest.push(item);
            }
        }

        let mut fresh: Vec<Value> = Vec::new();
        for word in words.iter().filter(|word| !is_blank(word)) {
            if fresh.iter().any(|line| line == word) {
                continue;
            }
            if rest.iter().any(|line| line == word) {
                if !self.handwritten.iter().any(|own| own == word) {
                    self.handwritten.push((*word).to_owned());
                }
            } else {
                self.handwritten.retain(|own| own != word);
                fresh.push(Value::from(*word));
            }
        }
        let index = match place {
            Place::Top => 0,
            Place::Same => index.unwrap_or(0),
        };
        rest.splice(index..index, fresh);
        *list = rest;

        if !words.is_empty() {
            self.subscriptions
                .insert(id.to_owned(), words.iter().copied().collect());
        }
        let wanted: HashSet<String> = self.wanted().into_iter().map(str::to_owned).collect();
        self.handwritten.retain(|line| wanted.contains(line));
        *list != before
    }
}

#[cfg(test)]
mod tests;
