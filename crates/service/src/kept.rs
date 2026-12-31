//! [`Kept`]: a store handle kept between requests, for a program that holds
//! the model in memory and must know when that copy is out of date.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use improv_core_model::Model;
use improv_store::{ChangeSet, Store, StoreError};

/// The least time from one load to the next that only a bound table's rows
/// ask for, or four times what the load took when that is longer: a table
/// written all the time must not keep the server loading.
const REREAD: Duration = Duration::from_secs(1);

/// What a Postgres model's listening thread last heard.
struct Heard {
    /// The model's data generation: pg_improv moves it on when it applies
    /// changed rows of a bound table.
    data: AtomicI64,
    /// The connection ended: changes may have been missed.
    gone: AtomicBool,
}

/// A store handle and what was last loaded or saved through it.
///
/// The handle itself holds what a Postgres save compares with, so a save
/// writes only what changed, and refuses a bound cell that SQL changed
/// since. A handle is dropped after any error, and a new one has loaded
/// nothing: [`Kept::moved`] then says to load again, so no save ever goes
/// through a handle that cannot check it.
pub struct Kept {
    target: String,
    store: Option<Store>,
    /// The store's version at the last load or save.
    tx: Option<i64>,
    heard: Option<Arc<Heard>>,
    /// `heard.data` as of the last load.
    data: i64,
    /// Changed rows alone ask for no load before this ([`REREAD`]).
    rest: Instant,
}

impl Kept {
    /// For the model at `target`; nothing is opened yet.
    pub fn new(target: &str) -> Self {
        Kept {
            target: target.to_owned(),
            store: None,
            tx: None,
            heard: None,
            data: 0,
            rest: Instant::now(),
        }
    }

    /// The store's version at the last load or save.
    pub fn tx(&self) -> Option<i64> {
        self.tx
    }

    /// Whether the model must be loaded again before it is read or saved
    /// over: nothing is loaded through this handle, another writer saved
    /// since, or rows of a bound table changed (which moves no version; a
    /// Postgres model under pg_improv 0.15+ says so by a notification).
    pub fn moved(&mut self) -> Result<bool, StoreError> {
        let Some(store) = &mut self.store else {
            return Ok(true);
        };
        let now = store.tx_high_water().inspect_err(|_| self.store = None)?;
        let rows = self.heard.as_ref().is_some_and(|h| {
            h.gone.load(Ordering::SeqCst) || h.data.load(Ordering::SeqCst) != self.data
        });
        Ok(Some(now) != self.tx || (rows && Instant::now() >= self.rest))
    }

    /// Load the model, opening the store when it is not open.
    pub fn load(&mut self) -> Result<Model, StoreError> {
        let mut store = match self.store.take() {
            Some(s) => s,
            None => Store::open(&self.target)?,
        };
        if (self.heard.as_ref()).is_none_or(|h| h.gone.load(Ordering::SeqCst)) {
            self.heard = listen(&mut store, &self.target);
        }
        // Before the load: rows that change during it are loaded again.
        if let Some(h) = &self.heard {
            self.data = h.data.load(Ordering::SeqCst);
        }
        let start = Instant::now();
        let model = store.load_model()?;
        self.rest = Instant::now() + REREAD.max(start.elapsed() * 4);
        self.tx = store.loaded_tx();
        self.store = Some(store);
        Ok(model)
    }

    /// Save `changes` of `model` over what was last loaded or saved. A
    /// conflict leaves [`Kept::moved`] true.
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

/// Follow a Postgres model's notifications on a thread with a connection of
/// its own, when its database sends them. The thread reads them as they
/// come, since a listener that does not holds up the server's queue; it
/// ends with its connection, or within 5 s of the returned value's drop.
fn listen(store: &mut Store, target: &str) -> Option<Arc<Heard>> {
    let failed = |e: String| {
        eprintln!("changes to bound tables are not followed until the next reload: {e}");
    };
    let listener = store.listen(target).map_err(|e| failed(e.to_string()));
    let mut listener = listener.ok()??;
    let heard = Arc::new(Heard {
        data: AtomicI64::new(0),
        gone: AtomicBool::new(false),
    });
    let weak = Arc::downgrade(&heard);
    std::thread::Builder::new()
        .name("improv-listen".into())
        .spawn(move || loop {
            let news = listener.wait(Duration::from_secs(5));
            let Some(heard) = weak.upgrade() else { return };
            match news {
                Ok(news) => {
                    if let Some(h) = news.last() {
                        heard.data.store(h.data, Ordering::SeqCst);
                    }
                }
                Err(_) => {
                    heard.gone.store(true, Ordering::SeqCst);
                    return;
                }
            }
        })
        .map_err(|e| failed(e.to_string()))
        .ok()?;
    Some(heard)
}
