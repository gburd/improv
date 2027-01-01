//! [`Kept`]: a store handle kept between requests, for a program that holds
//! the model in memory and must know when that copy is out of date.

use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use improv_core_model::Model;
use improv_store::{ChangeSet, Listener, Store, StoreError};

/// The least time from one load to the next that only a bound table's rows
/// ask for, or four times what the load took when that is longer: a table
/// written all the time must not keep the server loading.
const REREAD: Duration = Duration::from_secs(1);

/// After this long without a request the next one waits for a look at the
/// bound tables; sooner, what the last look saw will do.
const FRESH: Duration = Duration::from_secs(3);

/// The longest a request waits for a look. It holds up every other request
/// meanwhile, and a look may hang (a foreign table's server, say).
const LOOK_WAIT: Duration = Duration::from_secs(10);

/// How long after it failed a load, or a listener, for a bound table's rows
/// is tried again when nothing else asks for it.
const RETRY: Duration = Duration::from_secs(60);

/// A Postgres model's listening thread ([`follow`]).
struct Heard {
    news: Mutex<News>,
    /// Asks a listener that looks for a look ([`Heard::ask`]). `None` for
    /// one that is told.
    asks: Option<Sender<Sender<()>>>,
}

/// What the thread last heard.
struct News {
    /// The model's data generation: it moves when rows of a bound table
    /// changed.
    data: i64,
    /// The connection ended: changes may have been missed.
    gone: bool,
    /// A listener that looks does not before this.
    rests: Instant,
}

impl Heard {
    fn news(&self) -> MutexGuard<'_, News> {
        self.news.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ask for a look at the bound tables, for a listener that looks: it
    /// does nothing unasked. With `wait`, wait until it is done, unless the
    /// last one was so short a time ago that the listener still rests.
    fn ask(&self, wait: bool) {
        let Some(asks) = &self.asks else { return };
        let (done, looked) = mpsc::channel();
        // Under the lock the thread ends a look with, which answers all who
        // asked until then: nobody waits for a whole rest and another look.
        let news = self.news();
        let wait = wait && Instant::now() >= news.rests;
        let asked = asks.send(done).is_ok();
        drop(news);
        if asked && wait {
            // The thread drops `done` when it has looked, or when it ends.
            let _ = looked.recv_timeout(LOOK_WAIT);
        }
    }
}

/// A store handle and what was last loaded or saved through it.
///
/// The handle itself holds what a Postgres save compares with, so a save
/// writes only what changed, and refuses a bound cell that SQL changed
/// since. A handle is dropped after an error, and a new one has loaded
/// nothing: [`Kept::reload`] then loads again, so no save ever goes through a
/// handle that cannot check it.
pub struct Kept {
    target: String,
    store: Option<Store>,
    /// The store's version at the last load or save.
    tx: Option<i64>,
    heard: Option<Arc<Heard>>,
    /// [`News::data`] as of the last load.
    data: Option<i64>,
    /// Changed rows alone ask for no load before this ([`REREAD`]).
    rest: Instant,
    /// When a request that reads last came, or a load ended: what was read
    /// then is as good as what a look would find.
    asked: Option<Instant>,
    /// Why changed rows are not followed, or could not be loaded, and when
    /// that was.
    trouble: Option<(String, Instant)>,
}

impl Kept {
    /// For the model at `target`; nothing is opened yet.
    pub fn new(target: &str) -> Self {
        Kept {
            target: target.to_owned(),
            store: None,
            tx: None,
            heard: None,
            data: None,
            rest: Instant::now(),
            asked: None,
            trouble: None,
        }
    }

    /// The store's version at the last load or save.
    pub fn tx(&self) -> Option<i64> {
        self.tx
    }

    /// The model, loaded again because what was last loaded is out of date
    /// (another writer saved, or SQL changed rows of a bound table, which
    /// moves no version); `None` when that still stands. For a request that
    /// `writes`, or one that only reads.
    pub fn reload(&mut self, writes: bool) -> Result<Option<Model>, StoreError> {
        let now = Instant::now();
        let quiet = !writes && (self.asked.replace(now)).is_none_or(|t| now - t > FRESH);
        let Some(mut store) = self.store.take() else {
            return self.load().map(Some);
        };
        let moved = Some(store.tx_high_water()?) != self.tx;
        let rows = !moved && self.rows_moved(store.has_bindings(), writes, quiet);
        if !rows || Instant::now() < self.rest {
            self.store = Some(store);
            return moved.then(|| self.load()).transpose();
        }
        let read = self.read(&mut store);
        // Kept even when the load failed: what it loaded before still stands.
        self.store = Some(store);
        match read {
            Ok(model) => Ok(Some(model)),
            // SQL has made the table unreadable (two rows for one cell, say):
            // no reason to stop serving.
            Err(e) => {
                self.note(Some(format!(
                    "its bound tables changed and cannot be read, so the values from before \
                     are served: {e}"
                )));
                Ok(None)
            }
        }
    }

    /// Whether rows of a bound table changed since the last load, as far as
    /// the listener knows. One that looks is asked to, and waited for after a
    /// `quiet` time. `bound`: the model has a bound measure, and so needs a
    /// listener.
    fn rows_moved(&self, bound: bool, writes: bool, quiet: bool) -> bool {
        let retry = (self.trouble.as_ref()).map(|(_, since)| since.elapsed() >= RETRY);
        let Some(heard) = &self.heard else {
            return bound && !writes && retry.unwrap_or(true);
        };
        // A write asks for no look and takes nothing from one: to load SQL's
        // value just before it would be to overwrite it unseen, where the
        // save refuses to.
        if writes && heard.asks.is_some() {
            return false;
        }
        let moved = || {
            let news = heard.news();
            news.gone || Some(news.data) != self.data
        };
        if moved() || retry == Some(true) {
            return true;
        }
        heard.ask(quiet);
        moved()
    }

    /// Load the model, opening the store when it is not open.
    pub fn load(&mut self) -> Result<Model, StoreError> {
        let mut store = match self.store.take() {
            Some(s) => s,
            None => Store::open(&self.target)?,
        };
        let model = self.read(&mut store)?;
        self.store = Some(store);
        Ok(model)
    }

    /// Load the model through `store`, and see to it that changes to its
    /// bound tables are followed from then on.
    fn read(&mut self, store: &mut Store) -> Result<Model, StoreError> {
        let mut trouble = None;
        if (self.heard.as_ref()).is_none_or(|h| h.news().gone) {
            let listener = store.listen(&self.target).map_err(|e| e.to_string());
            self.heard = (listener.and_then(|l| l.map(follow).transpose())).unwrap_or_else(|e| {
                trouble = Some(format!("changes to its bound tables are not followed: {e}"));
                None
            });
            // So that what changes after this look is a change to the next.
            if let Some(h) = &self.heard {
                h.ask(true);
            }
        }
        // Before the load: rows that change during it are loaded again.
        self.data = self.heard.as_ref().map(|h| h.news().data);
        let start = Instant::now();
        let model = store.load_model();
        self.rest = Instant::now() + REREAD.max(start.elapsed() * 4);
        self.asked = Some(Instant::now());
        self.tx = store.loaded_tx();
        if model.is_ok() {
            self.note(trouble);
        }
        model
    }

    /// Keep what is wrong with the bound tables (`None`: nothing), and log it
    /// unless it was wrong before.
    fn note(&mut self, trouble: Option<String>) {
        let known = self.trouble.as_ref().map(|(why, _)| why);
        if let Some(why) = trouble.as_ref().filter(|t| known != Some(*t)) {
            eprintln!("{}: {why}", improv_store::model_label(&self.target));
        }
        self.trouble = trouble.map(|why| (why, Instant::now()));
    }

    /// Save `changes` of `model` over what was last loaded or saved. A
    /// conflict makes the next [`Kept::reload`] load.
    pub fn save(&mut self, model: &Model, changes: &ChangeSet) -> Result<(), StoreError> {
        let Some(mut store) = self.store.take() else {
            return Err(StoreError::Conflict("the store was reopened".into()));
        };
        store.save_changes(model, changes)?;
        self.tx = store.loaded_tx();
        self.store = Some(store);
        Ok(())
    }
}

/// Follow `listener` on a thread of its own, so that no request waits for it.
/// One that is told is read as the notifications come, since a listener that
/// does not holds up the server's queue; one that looks does so only when it
/// has rested and a request asked. The thread ends with its connection, or
/// once the returned value is dropped and it has rested.
fn follow(mut listener: Listener) -> Result<Arc<Heard>, String> {
    let (asks, asked) = mpsc::channel();
    let heard = Arc::new(Heard {
        news: Mutex::new(News {
            data: 0,
            gone: false,
            rests: Instant::now(),
        }),
        asks: listener.looks_at().map(|_| asks),
    });
    let weak = Arc::downgrade(&heard);
    let thread = std::thread::Builder::new().name("improv-listen".into());
    let run = move || loop {
        let mut waiting = Vec::new();
        if let Some(due) = listener.looks_at() {
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            let Ok(ask) = asked.recv() else { return };
            waiting.push(ask);
        }
        let news = listener.wait(Duration::from_secs(5));
        let Some(heard) = weak.upgrade() else { return };
        let mut last = heard.news();
        match news {
            Ok(news) => last.data = news.last().map_or(last.data, |h| h.data),
            Err(_) => last.gone = true,
        }
        last.rests = listener.looks_at().unwrap_or(last.rests);
        if last.gone {
            return;
        }
        waiting.extend(asked.try_iter());
    };
    thread.spawn(run).map_err(|e| e.to_string())?;
    Ok(heard)
}
