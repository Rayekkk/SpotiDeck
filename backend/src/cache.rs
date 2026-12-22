// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! Spotify's answers kept for a while, by what was asked. Two that ask for the same at once share one read.

use std::cell::RefCell;
use std::future::Future;
use std::rc::Rc;

use dk::Error;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::sp::mono;

const MOST: usize = 64;

/// The state (`Service::invalidate`) and the account a read belongs to: after a change of either its answer is old.
pub type Identity = (u64, u64);

pub struct Cache<T> {
    kept: RefCell<Vec<(String, Kept<T>)>>,
    reads: RefCell<Vec<Read<T>>>,
    tasks: RefCell<JoinSet<()>>,
}

#[derive(Clone)]
pub struct Kept<T> {
    pub until: f64,
    pub value: T,
}

struct Read<T> {
    key: String,
    identity: Identity,
    /// None until the read ends.
    answer: watch::Receiver<Option<Result<T, Error>>>,
}

impl<T> Default for Cache<T> {
    fn default() -> Self {
        Self {
            kept: RefCell::default(),
            reads: RefCell::default(),
            tasks: RefCell::default(),
        }
    }
}

impl<T: Clone + 'static> Cache<T> {
    /// What is kept for `key`, also past its time.
    pub fn get(&self, key: &str) -> Option<Kept<T>> {
        let kept = self.kept.borrow();
        let found = kept.iter().find(|(k, _)| k == key);
        found.map(|(_, kept)| kept.clone())
    }

    pub fn fresh(&self, key: &str) -> Option<T> {
        let kept = self.get(key).filter(|kept| kept.until > mono());
        kept.map(|kept| kept.value)
    }

    /// Keeps `value` until then, a time of `mono()`.
    pub fn keep(&self, key: &str, value: T, until: f64) {
        let new = Kept { until, value };
        let mut kept = self.kept.borrow_mut();
        match kept.iter_mut().find(|(k, _)| k == key) {
            Some((_, old)) => *old = new,
            None => kept.push((key.to_owned(), new)),
        }
        if kept.len() > MOST {
            kept.remove(0);
        }
    }

    pub fn forget(&self, key: &str) {
        self.kept.borrow_mut().retain(|(k, _)| k != key);
    }

    /// The answer of `load`, or of a read for the same that runs already. It goes on when its caller goes away.
    pub async fn read(
        self: &Rc<Self>,
        key: &str,
        identity: Identity,
        load: impl Future<Output = Result<T, Error>> + 'static,
    ) -> Result<T, Error> {
        let running = |read: &&Read<T>| read.identity == identity && read.key == key;
        let running = self
            .reads
            .borrow()
            .iter()
            .find(running)
            .map(|r| r.answer.clone());
        let mut answer = running.unwrap_or_else(|| self.start(key, identity, load));
        let answer = answer.wait_for(Option::is_some).await;
        let cancelled = || Error::other("the read was cancelled");
        // an error here: the task was aborted, by `close`
        answer
            .map_err(|_| cancelled())?
            .clone()
            .unwrap_or_else(|| Err(cancelled()))
    }

    fn start(
        self: &Rc<Self>,
        key: &str,
        identity: Identity,
        load: impl Future<Output = Result<T, Error>> + 'static,
    ) -> watch::Receiver<Option<Result<T, Error>>> {
        let (done, answer) = watch::channel(None);
        self.reads.borrow_mut().push(Read {
            key: key.to_owned(),
            identity,
            answer: answer.clone(),
        });
        let (this, key) = (Rc::downgrade(self), key.to_owned());
        let mut tasks = self.tasks.borrow_mut();
        while tasks.try_join_next().is_some() {}
        tasks.spawn_local(async move {
            let result = dk::caught_async(load).await;
            if let Some(cache) = this.upgrade() {
                let mut reads = cache.reads.borrow_mut();
                reads.retain(|read| read.identity != identity || read.key != key);
            }
            done.send_replace(Some(result));
        });
        answer
    }
}

/// What the service does to all its caches at once.
pub trait Forget {
    fn clear(&self);
    /// Also ends the running reads.
    fn close(&self);
}

impl<T> Forget for Cache<T> {
    fn clear(&self) {
        self.kept.borrow_mut().clear();
    }

    fn close(&self) {
        self.clear();
        self.reads.borrow_mut().clear();
        self.tasks.borrow_mut().abort_all();
    }
}
