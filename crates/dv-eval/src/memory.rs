//! Keeping a run within `--max-memory` (docs/design.md, "What a run keeps").

use crate::engine::Engine;
use crate::tasks::{Done, Task};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Results dropped at a time.
const BATCH: usize = 512;

/// Tasks finished between two looks at how much memory is in use.
const LOOK_EVERY: usize = 16;

pub(crate) struct Memory {
    max: usize,
    /// memory in use at which to sweep next
    sweep_at: AtomicUsize,
    finished: AtomicUsize,
    /// tasks that have a result to drop
    tasks: Mutex<Vec<Arc<Task>>>,
    /// held while sweeping; whether it was said that sweeping does not do
    warned: Mutex<bool>,
}

impl Memory {
    pub fn new(max: usize) -> Memory {
        Memory { max, sweep_at: (max - max / 8).into(), finished: 0.into(), tasks: Mutex::default(), warned: Mutex::default() }
    }
}

impl Engine {
    /// `t` has a result. Now and then: is there memory for more?
    pub(crate) fn finished(&self, t: &Arc<Task>) {
        let Some(m) = &self.memory else { return };
        m.tasks.lock().unwrap().push(t.clone());
        if m.finished.fetch_add(1, Ordering::Relaxed) % LOOK_EVERY == 0 && in_use() > m.sweep_at.load(Ordering::Relaxed) {
            self.sweep();
        }
    }

    /// Drop what the run can do without. What that frees is used again before the process grows,
    /// so the next sweep is due when it has grown some more, however much this one freed.
    pub fn sweep(&self) {
        let Some(m) = &self.memory else { return };
        let Ok(mut warned) = m.warned.try_lock() else { return };
        let tasks = std::mem::take(&mut *m.tasks.lock().unwrap());
        let before = tasks.len();
        // first what nothing has used but to print it; what others share only if that is too little
        let mut kept = self.drop_all(tasks, |t| t.take_unasked(), |dropped| self.registry.forget(dropped.iter().flat_map(|d| &d.keys)));
        if kept.len() > before / 2 {
            kept = self.drop_all(kept, |t| t.take_unused(), |_| ());
        }
        self.stats.dropped.fetch_add(before - kept.len(), Ordering::Relaxed);
        m.tasks.lock().unwrap().extend(kept);
        self.lazy_sets.lock().unwrap().values().for_each(|s| s.forget_tasks());
        self.forget_modules();
        self.registry.unload();
        self.modulo.clear();
        let now = in_use();
        m.sweep_at.store((m.max - m.max / 8).max(now + m.max / 32), Ordering::Relaxed);
        if now > m.max.saturating_add(m.max / 8) && !*warned {
            *warned = true;
            eprintln!("warning: using {} MB, more than --max-memory: what is being evaluated, and what it shares, needs it", now >> 20);
        }
    }

    /// Drop the results `take` takes, on as many threads as make new ones meanwhile. `gone` sees
    /// them first, a batch at a time. Returns the other tasks.
    fn drop_all(&self, tasks: Vec<Arc<Task>>, take: impl Fn(&Task) -> Option<Arc<Done>> + Sync, gone: impl Fn(&[Arc<Done>]) + Sync) -> Vec<Arc<Task>> {
        let left = Mutex::new(tasks);
        let batch = || {
            let mut left = left.lock().unwrap();
            let at = left.len().saturating_sub(BATCH);
            left.split_off(at)
        };
        let work = || {
            let mut kept = vec![];
            loop {
                let tasks = batch();
                if tasks.is_empty() {
                    return kept;
                }
                let mut dropped = vec![];
                for t in tasks {
                    match take(&t) {
                        Some(d) => dropped.push(d),
                        None => kept.push(t),
                    }
                }
                gone(&dropped);
            }
        };
        std::thread::scope(|s| {
            let others: Vec<_> = (1..self.jobs).map(|_| s.spawn(&work)).collect();
            let mut kept = work();
            others.into_iter().for_each(|o| kept.extend(o.join().expect("no panic")));
            kept
        })
    }
}

/// The process's own memory, in bytes: not the files it maps, the cache among them.
fn in_use() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").expect("--max-memory needs /proc/self/status");
    let kb = status.lines().find_map(|l| l.strip_prefix("RssAnon:")?.trim().strip_suffix(" kB")?.parse::<usize>().ok());
    kb.expect("/proc/self/status: RssAnon") << 10
}
