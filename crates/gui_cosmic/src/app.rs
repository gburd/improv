//! The window: a COSMIC application over one model. It holds a copy of the
//! model for drawing and talks to the model service (a thread) for
//! everything else, so nothing it does waits on a load, an engine build,
//! a recalculation or a save.

use std::sync::{mpsc, Arc};

use cosmic::app::{Core, Task};
use cosmic::iced::keyboard::{self, key::Named, Key, Modifiers};
use cosmic::iced::widget::canvas;
use cosmic::iced::{Length, Rectangle, Subscription};
use cosmic::widget;
use cosmic::{executor, ApplicationExt, Element};

use improv_core_model::{Locale, MeasureId, Model};
use improv_engine::session::Snapshot;

use crate::nav::{self, Extent, Move};
use crate::pivot::{self, Axis, Grid, Layout};
use crate::service::{self, CellEdit, LocalService, ModelService, Request, Update};
use crate::sheet::{self, Cell, Sheet, SheetProgram};

/// How many steps undo (and redo) keep; older ones are dropped.
pub const UNDO_DEPTH: usize = 100;

/// One undo (or redo) step: what to send the service to put it back.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// The cells as they were (each `None`: empty).
    Cells(Vec<CellEdit>),
    /// The structure as it was (no cells).
    Structure(Box<Model>),
}

/// Which stack the next answered change records into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Travel {
    Do,
    Undo,
    Redo,
}

/// The formula editor's state.
#[derive(Debug, Clone, PartialEq)]
pub struct FormulaEdit {
    pub measure: MeasureId,
    pub text: String,
    /// Why the last commit was refused, located in `text`.
    pub error: Option<improv_client::diagnostics::Diagnostic>,
}

/// The formula editor's widget id.
static FORMULA: std::sync::LazyLock<cosmic::widget::Id> =
    std::sync::LazyLock::new(|| cosmic::widget::Id::new("improv-formula-editor"));

/// The cell editor's widget id (to focus it when it opens).
static EDITOR: std::sync::LazyLock<cosmic::widget::Id> =
    std::sync::LazyLock::new(|| cosmic::widget::Id::new("improv-cell-editor"));

/// The reverse-DNS application id: the desktop entry, the icon and the
/// Wayland app id all use it.
pub const APP_ID: &str = "me.burd.Improv";

/// What `improv-cosmic` starts with.
pub struct Flags {
    /// The store: a file, `postgres://…?model=`, or `""` for in memory.
    pub target: String,
}

#[derive(Debug, Clone)]
pub enum Message {
    /// The model service said something.
    Service(Update),
    /// A measure was picked in the measure list.
    ShowMeasure(usize),
    Sheet(sheet::Event),
    /// A key the focused widgets did not take, and the text it typed.
    Key(Key, Modifiers, Option<String>),
    /// The cell editor's text changed.
    EditText(String),
    /// Enter in the cell editor: commit it.
    EditCommit,
    /// A formula in the list was picked to edit.
    EditFormula(usize),
    /// The formula editor's text changed.
    FormulaText(String),
    /// Enter in the formula editor: commit it.
    FormulaCommit,
    /// Tab in the formula editor, or a click on a candidate: accept it.
    Complete(usize),
    /// A category tile was picked up (the pivot gesture starts).
    Grab(improv_core_model::CategoryId),
    /// The pointer is over a tile strip, at a tile position in it.
    Hover(Axis, usize),
    /// The button was released over a strip: drop a held tile where it
    /// hovers.
    Drop,
    /// The button was released anywhere: a held tile not dropped is let go.
    Release,
    /// Page `i` shows item `j` of its category.
    Page(usize, usize),
    /// Swap rows and columns.
    Transpose,
    /// Saved view `i` (in id order) was picked: show it.
    OpenView(usize),
    /// The new view's name, as typed.
    ViewName(String),
    /// Save the current layout as a view with the typed name.
    SaveView,
    /// Show the grid as a chart, or back.
    ToggleChart,
    /// What the clipboard held for a paste (`None`: nothing readable).
    Pasted(Option<crate::clip::Pasted>),
    /// File ▸ Open… (the file chooser portal).
    Open,
    /// File ▸ Save As… (the file chooser portal).
    SaveAs,
    /// The file chooser answered (`None`: cancelled), for Open or Save As.
    Chosen(bool, Option<String>),
    /// A file was dropped on the window: open it.
    Dropped(std::path::PathBuf),
    /// The window's close button, or the window manager's.
    Close,
    /// The answer to the question [`App::leave`] asks: go, or stay here.
    LeaveAnyway,
    Stay,
    /// Cells were dropped from another application at this point of the
    /// window (system pixels): paste them at the cell there.
    #[cfg(windows)]
    DroppedCells(cosmic::iced::Point, Vec<Vec<String>>),
    /// A drag of the range out of the window ended: whether it was taken.
    #[cfg(windows)]
    DraggedOut(bool),
    /// A window opened: the main one takes drops from other applications.
    #[cfg(windows)]
    Opened(cosmic::iced::window::Id),
    /// Whether the window's own drop target is in place, or why not.
    #[cfg(windows)]
    DropTarget(Result<(), String>),
    /// Edit ▸ Undo (Ctrl+Z) and Redo (Ctrl+Shift+Z, Ctrl+Y).
    Undo,
    Redo,
    /// File ▸ Print… (the print portal).
    Print,
    /// The print request ended: what to say.
    Printed(String),
    /// Capture the window to [`SHOT_ENV`]'s file, then quit.
    Shoot,
    Shot(cosmic::iced::window::Screenshot),
}

/// Set to a `.png` path, the window captures itself there once the model
/// has loaded and quits: the screenshot check, and a capture on desktops
/// with no screenshot portal.
pub const SHOT_ENV: &str = "IMPROV_COSMIC_SHOT";

/// What ends this window's work on its model.
#[derive(Debug, Clone, PartialEq)]
pub enum Leave {
    /// The window closes.
    Close,
    /// Another store opens in it.
    Open(String),
}

/// The window state.
pub struct App {
    core: Core,
    target: String,
    /// The service's request channel: dropping it ends the service.
    service: mpsc::Sender<Request>,
    /// The cell being edited and its text, while the editor is open.
    editing: Option<(Cell, String)>,
    /// The name typed for a view to save.
    view_name: String,
    /// The measure shows as a chart instead of a grid.
    chart: bool,
    /// The category tile being dragged, and the strip and slot it is over.
    held: Option<(improv_core_model::CategoryId, Option<(Axis, usize)>)>,
    /// The formula being edited: its measure, its text, and where the last
    /// commit of it failed (located for the underline).
    formula: Option<FormulaEdit>,
    /// What undo and redo put back, newest last (at most [`UNDO_DEPTH`]).
    undo: Vec<Step>,
    redo: Vec<Step>,
    /// Where the next answered change goes: a normal one is undoable (and
    /// clears redo), an undo's is redoable, a redo's undoable again.
    travel: Travel,
    /// Edits sent to the service and not yet answered (the status line says
    /// so; the grid shows a cell's new value when the service has it).
    pending: usize,
    /// Why the last change is not in the store, if it is not.
    unsaved: Option<String>,
    /// Where the window goes once its changes are saved (`None`) or the user
    /// agrees to lose them (what would be lost). See [`App::leave`].
    leaving: Option<(Leave, Option<String>)>,
    /// The service's update stream, until the subscription takes it.
    updates: UpdateRx,
    model: Arc<Model>,
    snapshot: Snapshot,
    /// Measures in id order (the measure list).
    measures: Vec<MeasureId>,
    layout: Option<Layout>,
    grid: Option<Grid>,
    origin: Cell,
    cursor: Cell,
    /// Where a Shift+move or Shift+click range started.
    anchor: Option<Cell>,
    /// The grid canvas's place in the window, as it last reported it.
    bounds: Rectangle,
    locale: Locale,
    status: String,
}

impl App {
    /// A window over `service`, not yet started.
    pub fn with_service(core: Core, target: String, service: Box<dyn ModelService>) -> App {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        App {
            core,
            target,
            service: service::spawn(service, tx),
            editing: None,
            undo: Vec::new(),
            redo: Vec::new(),
            travel: Travel::Do,
            view_name: String::new(),
            chart: false,
            held: None,
            formula: None,
            pending: 0,
            unsaved: None,
            leaving: None,
            updates: UpdateRx(Arc::new(std::sync::Mutex::new(Some(rx)))),
            model: Arc::new(Model::new()),
            snapshot: Snapshot::default(),
            measures: Vec::new(),
            layout: None,
            grid: None,
            origin: Cell::default(),
            cursor: Cell::default(),
            anchor: None,
            bounds: Rectangle::default(),
            locale: Locale::from_env(),
            status: "Loading…".into(),
        }
    }

    /// Show `measure` in its natural layout.
    fn show(&mut self, measure: MeasureId) {
        self.layout = Layout::natural(&self.model, measure);
        self.relayout();
    }

    fn relayout(&mut self) {
        self.grid = self.layout.as_ref().map(|l| Grid::new(&self.model, l));
        self.origin = Cell::default();
        self.cursor = Cell::default();
        self.anchor = None;
    }

    /// The grid's and the view's extent.
    fn extent(&self) -> Extent {
        let Some(g) = &self.grid else {
            return Extent::default();
        };
        let (view_rows, view_cols) =
            sheet::whole(self.bounds.size(), g.rows.cats.len(), g.cols.cats.len());
        Extent {
            rows: g.rows.len(),
            cols: g.cols.len(),
            view_rows,
            view_cols,
        }
    }

    /// Move the cursor (extending the selection with `extend`), and scroll
    /// the view after it.
    pub fn go(&mut self, m: Move, extend: bool) {
        let e = self.extent();
        if extend {
            self.anchor.get_or_insert(self.cursor);
        } else {
            self.anchor = None;
        }
        self.cursor = nav::step(self.cursor, m, e);
        self.origin = nav::follow(self.origin, self.cursor, e);
    }

    /// The selected range, inclusive.
    pub fn selection(&self) -> (Cell, Cell) {
        nav::range(self.anchor, self.cursor)
    }

    /// What a key does in the grid, if anything.
    fn key(&mut self, key: &Key, mods: Modifiers, text: Option<&str>) -> Task<Message> {
        let asking = matches!(self.leaving, Some((_, Some(_))));
        if self.editing.is_some() || self.formula.is_some() || asking {
            // An editor or a question has the keyboard (Escape:
            // [`Self::on_escape`]).
            return Task::none();
        }
        if mods.control() {
            match key.as_ref() {
                Key::Character("z" | "Z") => {
                    self.travel(!mods.shift());
                    return Task::none();
                }
                Key::Character("y") => {
                    self.travel(false);
                    return Task::none();
                }
                Key::Character("c") => return self.copy(),
                #[cfg(windows)]
                Key::Character("v") => {
                    // HTML or text: libcosmic's Windows clipboard reads only
                    // text, so read the Win32 clipboard here.
                    return Task::done(
                        Message::Pasted(crate::win::paste().map(crate::clip::Pasted)).into(),
                    );
                }
                #[cfg(not(windows))]
                Key::Character("v") => {
                    // HTML or text where the clipboard has formats (Wayland);
                    // else (X11: `read_data` is None there) the plain text,
                    // read as TSV.
                    return cosmic::iced::clipboard::read_data::<crate::clip::Pasted>().then(|p| {
                        match p {
                            Some(p) => Task::done(Message::Pasted(Some(p)).into()),
                            None => cosmic::iced::clipboard::read().map(|t| {
                                Message::Pasted(
                                    t.map(|t| crate::clip::Pasted(crate::clip::from_tsv(&t))),
                                )
                                .into()
                            }),
                        }
                    });
                }
                _ => {}
            }
        }
        match key {
            Key::Named(Named::Enter | Named::F2) => return self.begin_edit(None),
            Key::Named(Named::Delete | Named::Backspace) => {
                self.editing = Some((self.cursor, String::new()));
                self.commit_edit();
                return Task::none();
            }
            _ => {}
        }
        // A printable key starts an edit holding it (not with Ctrl or Alt:
        // those are shortcuts).
        if let Some(t) = text.filter(|t| !t.is_empty() && t.chars().all(|c| !c.is_control())) {
            if !mods.control() && !mods.alt() && !mods.logo() {
                return self.begin_edit(Some(t.to_string()));
            }
        }
        let m = match key {
            Key::Named(Named::ArrowUp) => Move::Up,
            Key::Named(Named::ArrowDown) => Move::Down,
            Key::Named(Named::ArrowLeft) => Move::Left,
            Key::Named(Named::ArrowRight) | Key::Named(Named::Tab) => Move::Right,
            Key::Named(Named::PageUp) => Move::PageUp,
            Key::Named(Named::PageDown) => Move::PageDown,
            Key::Named(Named::Home) if mods.control() => Move::First,
            Key::Named(Named::End) if mods.control() => Move::Last,
            Key::Named(Named::Home) => Move::Home,
            Key::Named(Named::End) => Move::End,
            _ => return Task::none(),
        };
        self.go(m, mods.shift());
        Task::none()
    }

    /// Apply what the service said.
    pub fn apply(&mut self, u: Update) {
        match u {
            Update::Opened(model, snapshot) => {
                self.model = model;
                self.snapshot = snapshot;
                self.measures = self.model.measures.keys().copied().collect();
                self.measures.sort_by_key(|m| m.0);
                self.status = format!("{} measures", self.measures.len());
                if let Some(m) = self.measures.first().copied() {
                    self.show(m);
                }
            }
            Update::Edited(cells, changes, unsaved) => {
                self.pending = self.pending.saturating_sub(1);
                let prior = cells
                    .iter()
                    .map(|c| CellEdit {
                        measure: c.measure,
                        at: c.at.clone(),
                        value: self
                            .model
                            .input(c.measure, &improv_engine::decode_coord(&c.at))
                            .cloned(),
                    })
                    .collect();
                self.record(Step::Cells(prior));
                let model = Arc::make_mut(&mut self.model);
                for c in cells.iter() {
                    let at = improv_engine::decode_coord(&c.at);
                    match &c.value {
                        Some(v) => model.set_input(c.measure, at, v.clone()),
                        None => drop(model.inputs.remove(&(c.measure, at))),
                    }
                }
                service::apply_changes(&mut self.snapshot, &changes);
                self.status = unsaved.clone().unwrap_or_else(|| "saved".into());
                self.unsaved = unsaved;
            }
            Update::Restructured(structure, snapshot, unsaved) => {
                self.pending = self.pending.saturating_sub(1);
                self.record(Step::Structure(Box::new(crate::formulas::structure(
                    &self.model,
                ))));
                let model = Arc::make_mut(&mut self.model);
                let inputs = std::mem::take(&mut model.inputs);
                *model = (*structure).clone();
                model.inputs = inputs;
                self.snapshot = snapshot;
                // A formula may range over other categories now: lay its measure
                // out anew. Otherwise the pivot stays as it is.
                if let Some(l) = &self.layout {
                    let m = l.measure;
                    let cats = self.model.measures.get(&m).map(|m| &m.categories);
                    let same = cats.is_some_and(|c| {
                        c.len() == l.order.len() && c.iter().all(|c| l.order.contains(c))
                    });
                    if !same {
                        self.show(m);
                    }
                }
                self.formula = None;
                self.status = unsaved.clone().unwrap_or_else(|| "recalculated".into());
                self.unsaved = unsaved;
            }
            Update::SavedAs(target) => {
                self.pending = self.pending.saturating_sub(1);
                self.status = format!("saved as {target}");
                self.target = target;
                self.unsaved = None;
            }
            Update::Failed(e) => {
                self.pending = self.pending.saturating_sub(1);
                // An undo or redo that failed records nothing; the next
                // answered change is a normal one.
                self.travel = Travel::Do;
                // A refused formula is located in its text, and stays open.
                if let Some(f) = &mut self.formula {
                    f.error = Some(crate::formulas::build_error(&self.model, &f.text, &e));
                }
                self.status = e;
            }
        }
    }

    /// Pivot: move `cat` onto `axis` at slot `at`. The layout changes, not
    /// the formulas; a move that would empty rows or columns while a page
    /// could fill them is refused, and says so.
    pub fn pivot(&mut self, cat: improv_core_model::CategoryId, axis: Axis, at: usize) {
        let Some(l) = &mut self.layout else {
            return;
        };
        if l.place(&self.model, cat, axis, at) {
            self.relayout_keeping_layout();
            self.status.clear();
        } else {
            self.status = "rows and columns each need a category while one is on the pages".into();
        }
    }

    /// The grid again for the current layout (after a pivot or a page).
    fn relayout_keeping_layout(&mut self) {
        self.grid = self.layout.as_ref().map(|l| Grid::new(&self.model, l));
        let e = self.extent();
        self.cursor = Cell {
            row: self.cursor.row.min(e.rows.saturating_sub(1)),
            col: self.cursor.col.min(e.cols.saturating_sub(1)),
        };
        self.origin = nav::follow(Cell::default(), self.cursor, e);
        self.anchor = None;
    }

    /// Record `step` (what puts back the change just answered) on the
    /// stack the change's kind says.
    fn record(&mut self, step: Step) {
        let travel = std::mem::replace(&mut self.travel, Travel::Do);
        let stack = match travel {
            Travel::Do => {
                self.redo.clear();
                &mut self.undo
            }
            Travel::Redo => &mut self.undo,
            Travel::Undo => &mut self.redo,
        };
        if stack.len() >= UNDO_DEPTH {
            let _ = stack.remove(0);
        }
        stack.push(step);
    }

    /// Undo (`back`) or redo the last change: send the step that puts it
    /// back. One at a time: a second waits for the first's answer.
    pub fn travel(&mut self, back: bool) {
        if self.pending > 0 {
            self.status = "wait for the last change to land".into();
            return;
        }
        let Some(step) = (if back {
            self.undo.pop()
        } else {
            self.redo.pop()
        }) else {
            self.status = if back {
                "nothing to undo"
            } else {
                "nothing to redo"
            }
            .into();
            return;
        };
        self.travel = if back { Travel::Undo } else { Travel::Redo };
        let req = match step {
            Step::Cells(c) => Request::Edit(c),
            Step::Structure(s) => Request::Restructure(s),
        };
        self.pending += 1;
        self.status = if back { "undoing…" } else { "redoing…" }.into();
        if self.service.send(req).is_err() {
            self.pending -= 1;
            self.travel = Travel::Do;
            self.status = "the model thread stopped".into();
        }
    }

    /// Leave this model, to close the window or open another store in it. The
    /// changes on their way are saved first; asked again meanwhile, or when
    /// something would be lost, it asks the user ([`Message::LeaveAnyway`],
    /// [`Message::Stay`]).
    fn leave(&mut self, to: Leave) -> Task<Message> {
        if self.editing.is_some() {
            self.commit_edit();
        }
        let waited = self.leaving.take().is_some();
        let lost = if self.pending > 0 {
            if !waited {
                self.status = "waiting for the last change to be saved…".into();
                self.leaving = Some((to, None));
                return Task::none();
            }
            Some("The last change is still being saved.".into())
        } else if self.editing.is_some() {
            Some(format!("What you typed is not stored: {}", self.status))
        } else if let Some(why) = &self.unsaved {
            // `why` starts with "not saved".
            Some(format!("The last change is {why}"))
        } else if self.target.is_empty() && !self.undo.is_empty() {
            Some("This model is in memory only. Save As… keeps it.".into())
        } else {
            None
        };
        if lost.is_some() {
            self.leaving = Some((to, lost));
            return Task::none();
        }
        self.left(to)
    }

    /// Do what [`Self::leave`] was asked for.
    fn left(&mut self, to: Leave) -> Task<Message> {
        match to {
            Leave::Close => cosmic::iced::exit(),
            Leave::Open(target) => self.open_store(target),
        }
    }

    /// Open the store at `target` in this window: a new model service over
    /// it, the old one ended (see [`Self::leave`] for its changes).
    pub fn open_store(&mut self, target: String) -> Task<Message> {
        let core = std::mem::take(&mut self.core);
        *self = App::with_service(core, target.clone(), Box::new(LocalService::new(target)));
        let title = self.title();
        self.set_header_title(title.clone());
        match self.core.main_window_id() {
            Some(id) => self.set_window_title(title, id),
            None => Task::none(),
        }
    }

    /// Save the layout as a view named as typed: a new view, or the one by
    /// that name replaced. A structural change, so the service saves it.
    pub fn save_view(&mut self) {
        let name = self.view_name.trim().to_string();
        let Some(l) = &self.layout else {
            return;
        };
        if name.is_empty() {
            self.status = "name the view first".into();
            return;
        }
        let id = self
            .model
            .views
            .values()
            .find(|v| v.name.0 == name)
            .map_or_else(|| pivot::next_view_id(&self.model), |v| v.id);
        let mut s = crate::formulas::structure(&self.model);
        s.add_view(l.to_view(id, &name));
        self.pending += 1;
        self.status = format!("saving view '{name}'…");
        if self
            .service
            .send(Request::Restructure(Box::new(s)))
            .is_err()
        {
            self.pending -= 1;
            self.status = "the model thread stopped: the view is not saved".into();
        } else {
            self.view_name.clear();
        }
    }

    /// The selection's cells as text, row by row (`with_headers`: the
    /// column headers first and the row headers leading each row, as the
    /// HTML copy carries them).
    pub fn selection_text(&self, with_headers: bool) -> Vec<Vec<String>> {
        let (Some(l), Some(g)) = (&self.layout, &self.grid) else {
            return Vec::new();
        };
        let format = self.model.measures.get(&l.measure).and_then(|m| m.format);
        let (a, b) = self.selection();
        let names = |line: Option<Vec<improv_core_model::ItemId>>| {
            line.unwrap_or_default()
                .into_iter()
                .map(|i| pivot::item_name(&self.model, i))
                .collect::<Vec<_>>()
                .join(" / ")
        };
        let mut out = Vec::new();
        if with_headers {
            let mut h = vec![String::new()];
            h.extend((a.col..=b.col).map(|c| names(g.cols.line(c))));
            out.push(h);
        }
        for r in a.row..=b.row {
            let mut row = Vec::new();
            if with_headers {
                row.push(names(g.rows.line(r)));
            }
            for c in a.col..=b.col {
                let v = g
                    .key(r, c)
                    .and_then(|k| sheet::value(&self.model, &self.snapshot, l.measure, &k));
                // Unformatted numbers: what a spreadsheet reads back exactly.
                row.push(
                    v.map(|v| match v {
                        improv_engine::CellValue::Num(_) => v.to_string(),
                        other => other.formatted(format.as_ref(), &self.locale),
                    })
                    .unwrap_or_default(),
                );
            }
            out.push(row);
        }
        out
    }

    /// The whole grid as text with its headers (what Print prints).
    fn all_text(&mut self) -> Vec<Vec<String>> {
        let Some(g) = &self.grid else {
            return Vec::new();
        };
        let (rows, cols) = (g.rows.len(), g.cols.len());
        if rows == 0 || cols == 0 {
            return Vec::new();
        }
        let (anchor, cursor) = (self.anchor, self.cursor);
        self.anchor = Some(Cell::default());
        self.cursor = Cell {
            row: rows.min(10_000) - 1,
            col: cols - 1,
        };
        let out = self.selection_text(true);
        (self.anchor, self.cursor) = (anchor, cursor);
        out
    }

    /// The selection as TSV of its values and an HTML table with its
    /// headers (what a copy and a drag carry); `None` when it is empty.
    fn selection_range(&self) -> Option<crate::clip::Range> {
        let values = self.selection_text(false);
        (!values.is_empty()).then(|| crate::clip::Range {
            tsv: crate::clip::to_tsv(&values),
            html: crate::clip::to_html(&self.selection_text(true), true),
        })
    }

    /// Copy the selection: TSV of the values, and an HTML table with the
    /// headers. Through libcosmic's clipboard, rich formats reach Wayland
    /// only, so the TSV goes as plain text too (X11). On Windows the window
    /// writes both formats itself (`win`).
    pub fn copy(&mut self) -> Task<Message> {
        let Some(range) = self.selection_range() else {
            return Task::none();
        };
        let (a, b) = self.selection();
        self.status = format!("copied {} × {}", b.row - a.row + 1, b.col - a.col + 1);
        #[cfg(windows)]
        {
            if let Err(e) = crate::win::copy(&range.tsv, &range.html) {
                self.status = format!("not copied: {e}");
            }
            Task::none()
        }
        #[cfg(not(windows))]
        Task::batch([
            cosmic::iced::clipboard::write(range.tsv.clone()),
            cosmic::iced::clipboard::write_data(range),
        ])
    }

    /// Paste cells dropped at `at` (a point of the window, in logical
    /// pixels): the cell there takes their top-left.
    #[cfg(windows)]
    pub fn drop_cells(&mut self, at: cosmic::iced::Point, cells: &[Vec<String>]) {
        let Some(g) = &self.grid else {
            return;
        };
        let local = cosmic::iced::Point::new(at.x - self.bounds.x, at.y - self.bounds.y);
        let inside = self.bounds.contains(at);
        match sheet::cell_at(g, self.origin, local).filter(|_| inside) {
            Some(c) => {
                self.cursor = c;
                self.anchor = None;
                self.paste(cells);
            }
            None => self.status = "drop the cells on a cell of the grid".into(),
        }
    }

    /// Drag the selection out to another application, where the platform
    /// can (Windows); elsewhere nothing happens.
    fn drag_out(&mut self) -> Task<Message> {
        #[cfg(windows)]
        if let Some(r) = self.selection_range() {
            // Here, on the UI thread: the drag runs on its message loop.
            let done = crate::win::drag_out(&r.tsv, &r.html);
            return cosmic::task::future(async move { Message::DraggedOut(done.await) });
        }
        Task::none()
    }

    /// Paste `cells` with their top-left at the cursor, clipped to the grid:
    /// each text read by the measure's type, all sent as one edit (refused
    /// whole if any cell is). Derived measures take no paste.
    pub fn paste(&mut self, cells: &[Vec<String>]) {
        let (Some(l), Some(g)) = (&self.layout, &self.grid) else {
            return;
        };
        let Some(m) = self.model.measures.get(&l.measure) else {
            return;
        };
        if m.is_derived() {
            self.status = format!("{} is computed by its formula, not entered", m.name.0);
            return;
        }
        let ty = m.value_type;
        let mut edits = Vec::new();
        for (dr, row) in cells.iter().enumerate() {
            for (dc, text) in row.iter().enumerate() {
                let Some(k) = g.key(self.cursor.row + dr, self.cursor.col + dc) else {
                    continue;
                };
                match crate::entry::parse(&self.model, &self.locale, ty, text) {
                    Ok(value) => edits.push(CellEdit {
                        measure: l.measure,
                        at: k,
                        value,
                    }),
                    Err(e) => {
                        self.status = format!("not pasted: row {}, column {}: {e}", dr + 1, dc + 1);
                        return;
                    }
                }
            }
        }
        if edits.is_empty() {
            return;
        }
        let n = edits.len();
        self.pending += 1;
        if self.service.send(Request::Edit(edits)).is_err() {
            self.pending -= 1;
            self.status = "the model thread stopped: nothing is pasted".into();
        } else {
            self.status = format!("pasting {n} cells…");
        }
    }

    /// Open the formula editor on row `i` of the formula list.
    pub fn edit_formula(&mut self, i: usize) -> Task<Message> {
        let Some(row) = crate::formulas::rows(&self.model, &self.locale)
            .into_iter()
            .nth(i)
        else {
            return Task::none();
        };
        self.editing = None;
        self.formula = Some(FormulaEdit {
            measure: row.measure,
            text: row.text,
            error: None,
        });
        widget::text_input::focus(FORMULA.clone())
    }

    /// The completions for the formula being typed (its caret at the end).
    ///
    /// shortcut: the caret is taken to be at the end (libcosmic's text
    /// input does not report it); completing mid-text needs a caret query.
    pub fn completions(&self) -> Vec<improv_client::completion::Candidate> {
        match &self.formula {
            Some(f) => improv_client::completion::offer(&self.model, &f.text, f.text.len()),
            None => Vec::new(),
        }
    }

    /// Accept completion `i` at the end of the formula's text.
    fn accept(&mut self, i: usize) {
        let cands = self.completions();
        if let (Some(c), Some(f)) = (cands.get(i), &mut self.formula) {
            let (text, _) = improv_client::completion::accept(&f.text, f.text.len(), c);
            f.text = text;
        }
    }

    /// Commit the formula editor: parse, then ask the service to rebuild
    /// with it. A parse error stays in the editor, located; a build error
    /// comes back from the service ([`Update::Failed`]) and is located too.
    pub fn commit_formula(&mut self) {
        let Some(f) = &mut self.formula else {
            return;
        };
        let parsed = crate::formulas::parse(&self.model, &self.locale, &f.text)
            .map_err(|d| (d.message.clone(), d))
            .and_then(|formula| {
                crate::formulas::with_formula(&self.model, f.measure, formula).map_err(|e| {
                    let d = crate::formulas::build_error(&self.model, &f.text, &e);
                    (d.message.clone(), d)
                })
            });
        match parsed {
            Ok(structure) => {
                f.error = None;
                self.pending += 1;
                self.status = "recalculating…".into();
                if self
                    .service
                    .send(Request::Restructure(Box::new(structure)))
                    .is_err()
                {
                    self.pending -= 1;
                    self.status = "the model thread stopped: this formula is not applied".into();
                }
            }
            Err((msg, d)) => {
                f.error = Some(d);
                self.status = msg;
            }
        }
    }

    /// The cell under the cursor, if it is an input cell of the shown
    /// measure (derived cells are computed, not entered): its key and type.
    fn entry_cell(&self) -> Result<(MeasureId, improv_engine::CoordKey), String> {
        let (Some(l), Some(g)) = (&self.layout, &self.grid) else {
            return Err("no measure is shown".into());
        };
        let m = self
            .model
            .measures
            .get(&l.measure)
            .ok_or("no measure is shown")?;
        if m.is_derived() {
            return Err(format!(
                "{} is computed by its formula, not entered",
                m.name.0
            ));
        }
        let k = g
            .key(self.cursor.row, self.cursor.col)
            .ok_or("no cell here")?;
        Ok((l.measure, k))
    }

    /// Open the editor on the cursor's cell, holding `text` (what was
    /// typed) or, with `None`, the cell's value.
    pub fn begin_edit(&mut self, text: Option<String>) -> Task<Message> {
        let (measure, k) = match self.entry_cell() {
            Ok(c) => c,
            Err(e) => {
                self.status = e;
                return Task::none();
            }
        };
        let text = text.unwrap_or_else(|| {
            sheet::value(&self.model, &self.snapshot, measure, &k)
                .map(|v| v.to_string())
                .unwrap_or_default()
        });
        self.anchor = None;
        self.editing = Some((self.cursor, text));
        cosmic::widget::text_input::focus(EDITOR.clone())
    }

    /// Commit the editor: parse its text by the measure's type and send the
    /// edit. A text that does not parse keeps the editor open and says why.
    pub fn commit_edit(&mut self) {
        let Some((at, text)) = self.editing.take() else {
            return;
        };
        let cursor = std::mem::replace(&mut self.cursor, at);
        let cell = self.entry_cell();
        self.cursor = cursor;
        let (measure, k) = match cell {
            Ok(c) => c,
            Err(e) => {
                self.status = e;
                return;
            }
        };
        // Nobody changed the text: send nothing. The value may have more digits
        // than the 15 the editor shows. (With a change on its way the cell
        // may hold another value by now: send it.)
        let held = sheet::value(&self.model, &self.snapshot, measure, &k)
            .map(|v| v.to_string())
            .unwrap_or_default();
        if self.pending == 0 && text == held {
            return;
        }
        let ty = self.model.measures[&measure].value_type;
        match crate::entry::parse(&self.model, &self.locale, ty, &text) {
            Ok(value) => {
                self.pending += 1;
                self.status = "saving…".into();
                let edit = CellEdit {
                    measure,
                    at: k,
                    value,
                };
                if self.service.send(Request::Edit(vec![edit])).is_err() {
                    self.pending -= 1;
                    self.status = "the model thread stopped: this edit is not applied".into();
                }
            }
            Err(e) => {
                self.status = e;
                self.editing = Some((at, text));
            }
        }
    }

    /// The task that follows an update: a capture once the model is shown,
    /// when one was asked for.
    fn after(&self, opened: bool) -> Task<Message> {
        if opened && std::env::var_os(SHOT_ENV).is_some() {
            // Let a frame draw first.
            return cosmic::task::future(async {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                Message::Shoot
            });
        }
        Task::none()
    }

    fn title(&self) -> String {
        let name = if self.target.is_empty() {
            "Untitled".to_string()
        } else {
            std::path::Path::new(&self.target)
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_else(|| self.target.clone())
        };
        format!("{name} — Improv")
    }

    fn measure_name(&self, m: MeasureId) -> String {
        self.model
            .measures
            .get(&m)
            .map(|x| x.name.0.clone())
            .unwrap_or_default()
    }
}

/// Whether `m` is the user turning from the cell being edited to something
/// else. What was typed is stored first: it belongs to the cell on screen
/// now, and the message may show another measure, page or layout.
fn leaves_the_cell(m: &Message) -> bool {
    use sheet::Event;
    match m {
        Message::Sheet(Event::Clicked(_) | Event::Activated(_) | Event::Extended(_))
        | Message::ShowMeasure(_)
        | Message::EditFormula(_)
        | Message::Grab(_)
        | Message::Page(..)
        | Message::Transpose
        | Message::OpenView(_)
        | Message::SaveView
        | Message::ToggleChart
        | Message::Open
        | Message::SaveAs
        | Message::Undo
        | Message::Redo
        | Message::Print => true,
        #[cfg(windows)]
        Message::DroppedCells(..) => true,
        _ => false,
    }
}

/// The service's updates as a stream the runtime polls (the subscription
/// runs once, so it takes the receiver).
fn updates(rx: &UpdateRx) -> impl futures::Stream<Item = Message> {
    use futures::StreamExt as _;
    let rx = rx.0.lock().ok().and_then(|mut r| r.take());
    futures::stream::iter(rx).flatten().map(Message::Service)
}

/// The receiver, shared with the subscription (which runs once per service:
/// iced starts a subscription only when its hash is new to it).
#[derive(Clone)]
struct UpdateRx(Arc<std::sync::Mutex<Option<futures::channel::mpsc::UnboundedReceiver<Update>>>>);

impl std::hash::Hash for UpdateRx {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
}

/// What other applications drop on the window (Windows: our OLE drop
/// target; libcosmic's takes no text or HTML there), as messages. The
/// subscription runs once for the process, as the target is registered once.
#[cfg(windows)]
fn drops() -> impl futures::Stream<Item = Message> {
    use futures::StreamExt as _;
    crate::win::drops().map(|d| match d {
        crate::win::Dropped::Cells(at, cells) => Message::DroppedCells(at, cells),
        crate::win::Dropped::File(p) => Message::Dropped(p),
    })
}

impl cosmic::Application for App {
    type Executor = executor::Default;
    type Flags = Flags;
    type Message = Message;
    const APP_ID: &'static str = APP_ID;

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn init(core: Core, flags: Flags) -> (Self, Task<Message>) {
        let service = Box::new(LocalService::new(flags.target.clone()));
        let mut app = App::with_service(core, flags.target, service);
        let title = app.title();
        app.set_header_title(title.clone());
        let task = match app.core.main_window_id() {
            Some(id) => app.set_window_title(title, id),
            None => Task::none(),
        };
        (app, task)
    }

    fn subscription(&self) -> Subscription<Message> {
        // Text and HTML other applications drop (Windows: our OLE target,
        // registered once the window is open).
        #[cfg(windows)]
        let drops = Subscription::batch([
            Subscription::run(drops),
            cosmic::iced::window::open_events().map(Message::Opened),
        ]);
        #[cfg(not(windows))]
        let drops = Subscription::none();
        Subscription::batch([
            Subscription::run_with(self.updates.clone(), updates),
            drops,
            // A button released anywhere ends a tile drag (a strip's own
            // release has dropped it there first).
            cosmic::iced::event::listen_with(|e, _, _| match e {
                cosmic::iced::Event::Mouse(cosmic::iced::mouse::Event::ButtonReleased(
                    cosmic::iced::mouse::Button::Left,
                )) => Some(Message::Release),
                // The window manager's close (the header bar's button:
                // [`cosmic::Application::on_app_exit`]).
                cosmic::iced::Event::Window(cosmic::iced::window::Event::CloseRequested) => {
                    Some(Message::Close)
                }
                // A model file dropped on the window opens in it.
                cosmic::iced::Event::Window(cosmic::iced::window::Event::FileDropped(paths)) => {
                    paths.into_iter().next().map(Message::Dropped)
                }
                _ => None,
            }),
            // Keys no widget took (a focused text field keeps its own).
            keyboard::listen().filter_map(|e| match e {
                keyboard::Event::KeyPressed {
                    key,
                    modifiers,
                    text,
                    ..
                } => Some(Message::Key(key, modifiers, text.map(|t| t.to_string()))),
                _ => None,
            }),
        ])
    }

    /// The header bar's close button.
    fn on_app_exit(&mut self) -> Option<Message> {
        Some(Message::Close)
    }

    /// The question [`App::leave`] asks.
    fn dialog(&self) -> Option<Element<'_, Message>> {
        let (to, lost) = self.leaving.as_ref()?;
        let (title, go) = match to {
            Leave::Close => ("Close and lose changes?", "Close"),
            Leave::Open(_) => ("Open another model and lose changes?", "Open"),
        };
        let d = widget::dialog()
            .title(title)
            .body(lost.as_deref()?)
            .primary_action(widget::button::destructive(go).on_press(Message::LeaveAnyway))
            .secondary_action(widget::button::standard("Cancel").on_press(Message::Stay));
        Some(d.into())
    }

    /// Escape (libcosmic routes it here, focused editor or not): stay in this
    /// model, else close the cell editor unsaved, else drop the range.
    fn on_escape(&mut self) -> Task<Message> {
        if self.leaving.take().is_some()
            || self.editing.take().is_some()
            || self.formula.take().is_some()
        {
            self.status.clear();
        } else {
            self.anchor = None;
        }
        Task::none()
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        if self.editing.is_some() && leaves_the_cell(&message) {
            self.commit_edit();
            // Refused: the editor keeps the text, and nothing moves under it.
            if self.editing.is_some() {
                return Task::none();
            }
        }
        match message {
            Message::Service(u) => {
                let opened = matches!(u, Update::Opened(..));
                if matches!(u, Update::Failed(_)) {
                    // The change was refused: stay, to show why.
                    self.leaving = None;
                }
                self.apply(u);
                if self.pending == 0 && matches!(self.leaving, Some((_, None))) {
                    if let Some((to, _)) = self.leaving.take() {
                        return self.leave(to);
                    }
                }
                return self.after(opened);
            }
            Message::Close => return self.leave(Leave::Close),
            Message::Stay => self.leaving = None,
            Message::LeaveAnyway => {
                if let Some((to, _)) = self.leaving.take() {
                    return self.left(to);
                }
            }
            Message::Shoot => {
                if let Some(id) = self.core.main_window_id() {
                    return cosmic::iced::window::screenshot(id).map(|s| Message::Shot(s).into());
                }
            }
            Message::Shot(shot) => {
                if let Some(path) = std::env::var_os(SHOT_ENV) {
                    if let Err(e) = crate::shot::write_png(&shot, std::path::Path::new(&path)) {
                        eprintln!("improv-cosmic: {e}");
                    }
                }
                return cosmic::iced::exit();
            }
            Message::ShowMeasure(i) => {
                if let Some(m) = self.measures.get(i).copied() {
                    self.show(m);
                }
            }
            Message::Sheet(sheet::Event::Scrolled(to)) => self.origin = to,
            Message::Sheet(sheet::Event::Clicked(c)) => {
                self.cursor = c;
                self.anchor = None;
            }
            Message::Sheet(sheet::Event::Activated(c)) => {
                self.cursor = c;
                return self.begin_edit(None);
            }
            Message::EditText(t) => {
                if let Some((_, text)) = &mut self.editing {
                    *text = t;
                }
            }
            Message::EditFormula(i) => return self.edit_formula(i),
            Message::Grab(c) => self.held = Some((c, None)),
            Message::Hover(axis, at) => {
                if let Some((_, over)) = &mut self.held {
                    *over = Some((axis, at));
                }
            }
            Message::Drop => {
                if let Some((c, Some((axis, at)))) = self.held.take() {
                    self.pivot(c, axis, at);
                }
                self.held = None;
            }
            Message::Release => self.held = None,
            Message::OpenView(i) => {
                let id = pivot::views(&self.model).get(i).map(|(id, _)| *id);
                match id
                    .and_then(|id| self.model.views.get(&id))
                    .and_then(|v| Layout::from_view(&self.model, v))
                {
                    Some(l) => {
                        self.layout = Some(l);
                        self.relayout_keeping_layout();
                        self.cursor = Cell::default();
                        self.origin = Cell::default();
                    }
                    None => self.status = "that view's measure no longer exists".into(),
                }
            }
            Message::ViewName(n) => self.view_name = n,
            Message::SaveView => self.save_view(),
            Message::ToggleChart => self.chart = !self.chart,
            Message::Open => return choose(false),
            Message::SaveAs => return choose(true),
            Message::Chosen(_, None) => {}
            Message::Chosen(false, Some(path)) => return self.leave(Leave::Open(path)),
            Message::Chosen(true, Some(path)) => {
                self.pending += 1;
                self.status = "saving…".into();
                if self.service.send(Request::SaveAs(path)).is_err() {
                    self.pending -= 1;
                    self.status = "the model thread stopped: not saved".into();
                }
            }
            Message::Dropped(p) => {
                return self.leave(Leave::Open(p.to_string_lossy().into_owned()))
            }
            #[cfg(windows)]
            Message::DroppedCells(at, cells) => {
                // The drop target speaks system pixels; the grid, the app's.
                let s = self.core.scale_factor();
                self.drop_cells(cosmic::iced::Point::new(at.x / s, at.y / s), &cells);
            }
            #[cfg(windows)]
            Message::DraggedOut(taken) => {
                if taken {
                    let (a, b) = self.selection();
                    self.status = format!("dragged {} × {}", b.row - a.row + 1, b.col - a.col + 1);
                }
            }
            #[cfg(windows)]
            Message::Opened(id) => {
                if self.core.main_window_id() == Some(id) {
                    return crate::win::take_drops(id).map(|r| Message::DropTarget(r).into());
                }
            }
            #[cfg(windows)]
            Message::DropTarget(r) => {
                if let Err(e) = r {
                    eprintln!("improv-cosmic: drops from other applications are off: {e}");
                }
            }
            Message::Undo => self.travel(true),
            Message::Redo => self.travel(false),
            Message::Print => {
                let mut rows = self.all_text();
                if rows.is_empty() {
                    self.status = "nothing to print".into();
                    return Task::none();
                }
                let title = self
                    .layout
                    .as_ref()
                    .map(|l| self.measure_name(l.measure))
                    .unwrap_or_default();
                // shortcut: prints at most 10,000 rows; a bigger grid prints
                // its first ones (a page run of a million rows helps no one).
                rows.truncate(10_001);
                let pdf = crate::print::table(&title, &rows);
                self.status = "printing…".into();
                return cosmic::task::future(async move {
                    Message::Printed(crate::print::send(&title, pdf).await)
                });
            }
            Message::Printed(s) => self.status = s,
            Message::Pasted(p) => match p {
                Some(p) => self.paste(&p.0),
                None => self.status = "nothing to paste".into(),
            },
            Message::Page(i, j) => {
                if let Some(l) = &mut self.layout {
                    let cat = l.page_cats().get(i).copied();
                    let item = cat.and_then(|c| pivot::items(&self.model, c).get(j).copied());
                    if let Some(item) = item {
                        l.set_page(&self.model, i, item);
                        self.relayout_keeping_layout();
                    }
                }
            }
            Message::Transpose => {
                if let Some(l) = &mut self.layout {
                    l.transpose();
                    self.relayout_keeping_layout();
                }
            }
            Message::FormulaText(t) => {
                if let Some(f) = &mut self.formula {
                    f.text = t;
                    f.error = None;
                }
            }
            Message::FormulaCommit => {
                // Enter with a list showing accepts the first candidate.
                if !self.completions().is_empty() {
                    self.accept(0);
                } else {
                    self.commit_formula();
                }
            }
            Message::Complete(i) => {
                self.accept(i);
                return widget::text_input::focus(FORMULA.clone());
            }
            Message::EditCommit => {
                self.commit_edit();
                if self.editing.is_none() {
                    self.go(Move::Down, false);
                }
            }
            Message::Sheet(sheet::Event::Extended(c)) => {
                self.anchor.get_or_insert(self.cursor);
                self.cursor = c;
            }
            Message::Sheet(sheet::Event::Placed(bounds)) => self.bounds = bounds,
            Message::Sheet(sheet::Event::DragOut) => return self.drag_out(),
            Message::Key(key, mods, text) => return self.key(&key, mods, text.as_deref()),
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Message> {
        let names: Vec<String> = self
            .measures
            .iter()
            .map(|m| self.measure_name(*m))
            .collect();
        let shown = self
            .layout
            .as_ref()
            .and_then(|l| self.measures.iter().position(|m| *m == l.measure));
        let views: Vec<String> = pivot::views(&self.model)
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        let bar = widget::row::with_capacity(11)
            .push(widget::button::standard("Open…").on_press(Message::Open))
            .push(widget::button::standard("Save As…").on_press(Message::SaveAs))
            .push(widget::button::standard("Print…").on_press(Message::Print))
            .push(
                widget::button::standard("Undo")
                    .on_press_maybe((!self.undo.is_empty()).then_some(Message::Undo)),
            )
            .push(
                widget::button::standard("Redo")
                    .on_press_maybe((!self.redo.is_empty()).then_some(Message::Redo)),
            )
            .push(widget::dropdown(names, shown, Message::ShowMeasure))
            .push(widget::dropdown(views, None, Message::OpenView).placeholder("Views"))
            .push(
                widget::text_input::text_input("New view", self.view_name.as_str())
                    .on_input(Message::ViewName)
                    .on_submit(|_| Message::SaveView)
                    .width(Length::Fixed(160.0)),
            )
            .push(widget::button::standard("Save view").on_press(Message::SaveView))
            .push(
                widget::button::standard(if self.chart { "Grid" } else { "Chart" })
                    .on_press(Message::ToggleChart),
            )
            .push(widget::space::horizontal())
            .push(widget::text::caption(self.status.clone()))
            .spacing(cosmic::theme::spacing().space_s)
            .align_y(cosmic::iced::Alignment::Center);
        let body: Element<'_, Message> = match (&self.layout, &self.grid) {
            (Some(l), Some(g)) if self.chart => {
                let data = crate::chart::data(&self.model, &self.snapshot, l.measure, g);
                let note = data.truncated.then(|| {
                    format!(
                        "the first {} rows and {} columns",
                        crate::chart::MAX_GROUPS,
                        crate::chart::MAX_SERIES
                    )
                });
                let mut col = widget::column::with_capacity(2);
                if let Some(n) = note {
                    col = col.push(widget::text::caption(n));
                }
                col.push(
                    widget::canvas(ChartView(data))
                        .width(Length::Fill)
                        .height(Length::Fill),
                )
                .into()
            }
            (Some(l), Some(g)) => {
                let grid = widget::canvas(SheetProgram {
                    sheet: Sheet {
                        model: &self.model,
                        snapshot: &self.snapshot,
                        measure: l.measure,
                        grid: g,
                        format: self.model.measures.get(&l.measure).and_then(|m| m.format),
                        locale: &self.locale,
                        origin: self.origin,
                        cursor: self.cursor,
                        selection: self.selection(),
                        bounds: self.bounds,
                        editing: self.editing.as_ref().map(|(c, _)| *c),
                        drag_out: cfg!(windows),
                    },
                    on_event: Message::Sheet,
                })
                .width(Length::Fill)
                .height(Length::Fill);
                match &self.editing {
                    // The editor sits on its cell, while the cell is in view.
                    Some((at, text)) => {
                        match sheet::cell_rect(g, self.origin, *at, self.bounds.size()) {
                            Some(r) => cosmic::iced::widget::stack![
                                grid,
                                cosmic::iced::widget::pin(
                                    widget::text_input::text_input("", text.as_str())
                                        .id(EDITOR.clone())
                                        .on_input(Message::EditText)
                                        .on_submit(|_| Message::EditCommit)
                                        .width(Length::Fixed(r.width))
                                )
                                .position(r.position())
                            ]
                            .into(),
                            None => grid.into(),
                        }
                    }
                    None => grid.into(),
                }
            }
            _ => widget::container(widget::text::body(self.status.clone()))
                .center(Length::Fill)
                .into(),
        };
        widget::column::with_capacity(4)
            .push(bar)
            .push(self.tiles())
            .push(body)
            .push(self.formula_pane())
            .spacing(cosmic::theme::spacing().space_s)
            .padding(cosmic::theme::spacing().space_s)
            .into()
    }
}

impl App {
    /// The category tiles, in three strips: Rows, Columns and Pages. Press
    /// a tile and release it over a strip to move it there (before the tile
    /// under the pointer, or at the end): Improv's pivot. A page tile picks
    /// the item its page shows.
    fn tiles(&self) -> Element<'_, Message> {
        let space = cosmic::theme::spacing();
        let Some(l) = &self.layout else {
            return widget::space::horizontal().into();
        };
        let held = self.held.map(|(c, _)| c);
        let over = self.held.and_then(|(_, o)| o);
        let strip = |axis: Axis, title: &'static str, cats: &[improv_core_model::CategoryId]| {
            let mut r = widget::row::with_capacity(cats.len() + 2)
                .spacing(space.space_xxs)
                .align_y(cosmic::iced::Alignment::Center)
                .push(widget::text::caption(title));
            for (i, c) in cats.iter().enumerate() {
                let name = pivot::category_name(&self.model, *c);
                let tile: Element<'_, Message> = if axis == Axis::Pages {
                    let items = pivot::items(&self.model, *c);
                    let names: Vec<String> = items
                        .iter()
                        .map(|it| pivot::item_name(&self.model, *it))
                        .collect();
                    let sel = l
                        .page_items
                        .get(i)
                        .and_then(|p| items.iter().position(|it| it == p));
                    widget::row::with_capacity(2)
                        .spacing(space.space_xxs)
                        .align_y(cosmic::iced::Alignment::Center)
                        .push(tile_button(name, held == Some(*c), Message::Grab(*c)))
                        .push(widget::dropdown(names, sel, move |j| Message::Page(i, j)))
                        .into()
                } else {
                    tile_button(name, held == Some(*c), Message::Grab(*c))
                };
                let marker = over == Some((axis, i));
                r = r.push(
                    widget::mouse_area(widget::container(tile).padding(if marker {
                        [0, 0, 0, 4]
                    } else {
                        [0, 0, 0, 0]
                    }))
                    .on_enter(Message::Hover(axis, i))
                    .on_release(Message::Drop),
                );
            }
            // The rest of the strip: drop at its end.
            r = r.push(
                widget::mouse_area(
                    widget::container(widget::space::horizontal())
                        .height(Length::Fixed(32.0))
                        .width(Length::Fill),
                )
                .on_enter(Message::Hover(axis, cats.len()))
                .on_release(Message::Drop),
            );
            widget::container(r)
                .padding(space.space_xxs)
                .class(cosmic::theme::Container::Card)
                .width(Length::Fill)
        };
        widget::column::with_capacity(2)
            .spacing(space.space_xxs)
            .push(
                widget::row::with_capacity(3)
                    .spacing(space.space_xxs)
                    .push(strip(Axis::Rows, "Rows", l.row_cats()))
                    .push(strip(Axis::Cols, "Columns", l.col_cats()))
                    .push(widget::button::standard("Swap").on_press(Message::Transpose)),
            )
            .push(strip(Axis::Pages, "Pages", l.page_cats()))
            .into()
    }

    /// The formula list under the grid, Improv's numbered `Name = formula`
    /// rows: a click opens a row in the editor; a refused formula shows its
    /// error (the span, the message and the hint) under it, and the names
    /// that complete the word at its end show as buttons (Enter takes the
    /// first).
    fn formula_pane(&self) -> Element<'_, Message> {
        let space = cosmic::theme::spacing();
        let mut list = widget::column::with_capacity(4).spacing(space.space_xxs);
        for (i, row) in crate::formulas::rows(&self.model, &self.locale)
            .into_iter()
            .enumerate()
        {
            let label = format!("{}. {} =", i + 1, row.target);
            let line: Element<'_, Message> = match &self.formula {
                Some(f) if f.measure == row.measure => {
                    let mut col = widget::column::with_capacity(4).spacing(space.space_xxs);
                    col = col.push(
                        widget::row::with_capacity(2)
                            .push(widget::text::body(label))
                            .push(
                                widget::text_input::text_input("", f.text.as_str())
                                    .id(FORMULA.clone())
                                    .on_input(Message::FormulaText)
                                    .on_submit(|_| Message::FormulaCommit)
                                    .on_tab(Message::Complete(0)),
                            )
                            .spacing(space.space_xs)
                            .align_y(cosmic::iced::Alignment::Center),
                    );
                    if let Some(d) = &f.error {
                        col = col.push(error_line(&f.text, d));
                    }
                    let cands = self.completions();
                    if !cands.is_empty() {
                        let mut r =
                            widget::row::with_capacity(cands.len()).spacing(space.space_xxs);
                        for (j, c) in cands.iter().enumerate() {
                            r = r.push(
                                widget::button::text(format!("{}  {}", c.hint(), c.doc()))
                                    .on_press(Message::Complete(j)),
                            );
                        }
                        col = col.push(r);
                    }
                    col.into()
                }
                _ => widget::button::custom(
                    widget::row::with_capacity(2)
                        .push(widget::text::body(label))
                        .push(widget::text::monotext(row.text))
                        .spacing(space.space_xs),
                )
                .class(cosmic::theme::Button::Text)
                .on_press(Message::EditFormula(i))
                .into(),
            };
            list = list.push(line);
        }
        widget::container(list).padding(space.space_xs).into()
    }
}

/// The file chooser (the XDG portal on the free Unixes, the native dialog
/// on Windows) for an Improv store: to open one, or (`save`) to name a new
/// one. Answers [`Message::Chosen`].
fn choose(save: bool) -> Task<Message> {
    use cosmic::dialog::file_chooser::{self, FileFilter};
    // The portal's filter (ashpd) takes globs; rfd's (Windows) extensions.
    #[cfg(not(windows))]
    let filter = FileFilter::new("Improv models")
        .glob("*.db")
        .glob("*.improv");
    #[cfg(windows)]
    let filter = FileFilter::new("Improv models")
        .extension("db")
        .extension("improv");
    cosmic::task::future(async move {
        let url = if save {
            file_chooser::save::Dialog::new()
                .title("Save the model as".to_string())
                .filter(filter)
                .save_file()
                .await
                .ok()
                .and_then(|r| r.url().cloned())
        } else {
            file_chooser::open::Dialog::new()
                .title("Open a model".to_string())
                .filter(filter)
                .open_file()
                .await
                .ok()
                .map(|r| r.url().clone())
        };
        let path = url
            .filter(|u| u.scheme() == "file")
            .and_then(|u| u.to_file_path().ok())
            .map(|p| p.to_string_lossy().into_owned());
        Message::Chosen(save, path)
    })
}

/// A chart that owns its data (the canvas is built each view).
struct ChartView(crate::chart::Data);

impl canvas::Program<Message, cosmic::Theme> for ChartView {
    type State = ();

    fn draw(
        &self,
        state: &(),
        renderer: &cosmic::Renderer,
        theme: &cosmic::Theme,
        bounds: cosmic::iced::Rectangle,
        cursor: cosmic::iced::mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        <crate::chart::Chart<'_> as canvas::Program<Message, cosmic::Theme>>::draw(
            &crate::chart::Chart { data: &self.0 },
            state,
            renderer,
            theme,
            bounds,
            cursor,
        )
    }
}

/// A category tile: a pill in the button colors, the accent while it is
/// held. Not a button: a button takes the press, and the pivot needs it.
fn tile_button<'a>(name: String, held: bool, grab: Message) -> Element<'a, Message> {
    let pill = widget::container(widget::text::body(name))
        .padding([4, 12])
        .class(cosmic::theme::Container::custom(
            move |t: &cosmic::Theme| {
                let c = t.cosmic();
                let (bg, fg) = if held {
                    (c.accent_color(), c.on_accent_color())
                } else {
                    (c.button_bg_color(), c.on_bg_color())
                };
                cosmic::iced::widget::container::Style {
                    background: Some(cosmic::iced::Color::from(bg).into()),
                    text_color: Some(fg.into()),
                    border: cosmic::iced::Border {
                        radius: c.corner_radii.radius_xl.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }
            },
        ));
    widget::mouse_area(pill)
        .on_press(grab)
        .interaction(cosmic::iced::mouse::Interaction::Grab)
        .into()
}

/// A formula error: the text with the span marked under it (`^^^`), the
/// message, and the hint.
fn error_line<'a>(text: &str, d: &improv_client::diagnostics::Diagnostic) -> Element<'a, Message> {
    let mut col = widget::column::with_capacity(3);
    if let Some(r) = &d.span {
        col = col.push(widget::text::monotext(crate::formulas::caret_line(
            text,
            r.clone(),
        )));
    }
    col = col.push(widget::text::body(d.message.clone()).class(cosmic::theme::Text::Accent));
    if let Some(h) = &d.hint {
        col = col.push(widget::text::caption(h.clone()));
    }
    col.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::tests::revenue_model;
    use improv_core_model::{CategoryId, ItemId, Measure, MeasureKind, Name, ValueType};

    /// A window over `model`, opened as the service would open it, with a
    /// view of `rows` × `cols` whole cells.
    pub(crate) fn opened(model: Model, rows: usize, cols: usize) -> App {
        let mut app = App::with_service(Core::default(), String::new(), Box::new(Idle));
        app.apply(Update::Opened(Arc::new(model), Snapshot::default()));
        let (cats_r, cats_c) = app.grid.as_ref().map_or((1, 1), |g| {
            (g.rows.cats.len().max(1), g.cols.cats.len().max(1))
        });
        app.bounds.width = sheet::HEAD_W * cats_r as f32 + sheet::COL_W * cols as f32;
        app.bounds.height = sheet::ROW_H * cats_c as f32 + sheet::ROW_H * rows as f32;
        app
    }

    /// A service that never answers: tests feed the window updates.
    struct Idle;

    impl ModelService for Idle {
        fn open(&mut self) -> Result<(Model, Snapshot), String> {
            Err("idle".into())
        }
        fn edit(&mut self, _: Vec<CellEdit>) -> Result<service::Edited, String> {
            Err("idle".into())
        }
        fn restructure(&mut self, _: Model) -> Result<(Snapshot, Option<String>), String> {
            Err("idle".into())
        }
        fn save_as(&mut self, _: String) -> Result<(), String> {
            Err("idle".into())
        }
    }

    /// One input measure over A × B, `n` items each.
    fn square(n: u32) -> Model {
        let mut m = Model::new();
        let (a, b) = (CategoryId(1), CategoryId(2));
        m.add_category(a, "A");
        m.add_category(b, "B");
        for i in 0..n {
            m.add_item(ItemId(10_000 + i), a, format!("a{i}"));
            m.add_item(ItemId(20_000 + i), b, format!("b{i}"));
        }
        m.add_measure(Measure {
            id: MeasureId(1),
            name: Name("V".into()),
            value_type: ValueType::Number,
            categories: vec![a, b],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        m
    }

    #[test]
    fn opening_shows_the_first_measure() {
        let app = opened(revenue_model(), 10, 5);
        assert_eq!(app.layout.as_ref().map(|l| l.measure), Some(MeasureId(100)));
        assert_eq!(app.status, "3 measures");
        assert_eq!(app.title(), "Untitled — Improv");
    }

    #[test]
    fn keys_move_the_cursor_and_the_view_follows_over_a_million_cells() {
        // 1000 × 1000 = 10^6 cells.
        let mut app = opened(square(1000), 20, 5);
        let ctrl = Modifiers::CTRL;
        let _ = app.key(&Key::Named(Named::End), ctrl, None);
        assert_eq!(app.cursor, Cell { row: 999, col: 999 });
        assert_eq!(app.origin, Cell { row: 980, col: 995 });
        let _ = app.key(&Key::Named(Named::Home), ctrl, None);
        assert_eq!((app.cursor, app.origin), (Cell::default(), Cell::default()));
        let _ = app.key(&Key::Named(Named::PageDown), Modifiers::empty(), None);
        assert_eq!(app.cursor.row, 20);
        assert_eq!(app.origin.row, 1);
        // An unbound key does nothing.
        let _ = app.key(&Key::Named(Named::Insert), Modifiers::empty(), None);
        assert_eq!(app.cursor.row, 20);
    }

    #[test]
    fn shift_extends_a_range_and_a_plain_move_drops_it() {
        let mut app = opened(square(10), 20, 5);
        let _ = app.key(&Key::Named(Named::ArrowDown), Modifiers::SHIFT, None);
        let _ = app.key(&Key::Named(Named::ArrowRight), Modifiers::SHIFT, None);
        assert_eq!(app.selection(), (Cell::default(), Cell { row: 1, col: 1 }));
        let _ = cosmic::Application::update(
            &mut app,
            Message::Sheet(sheet::Event::Extended(Cell { row: 3, col: 2 })),
        );
        // The anchor stays where Shift started.
        assert_eq!(app.selection(), (Cell::default(), Cell { row: 3, col: 2 }));
        let _ = app.key(&Key::Named(Named::ArrowUp), Modifiers::empty(), None);
        assert_eq!(
            app.selection(),
            (Cell { row: 2, col: 2 }, Cell { row: 2, col: 2 })
        );
    }

    /// A window over `model` whose service is a real one, in memory, on its
    /// thread: tests send edits and wait for the answer.
    fn live(model: Model) -> (App, futures::channel::mpsc::UnboundedReceiver<Update>) {
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let svc = service::tests::memory(model);
        let mut app = App::with_service(Core::default(), String::new(), Box::new(Idle));
        app.service = service::spawn(Box::new(svc), tx);
        let opened = next(&mut rx);
        app.apply(opened);
        app.bounds.width = 800.0;
        app.bounds.height = 600.0;
        (app, rx)
    }

    fn next(rx: &mut futures::channel::mpsc::UnboundedReceiver<Update>) -> Update {
        futures::executor::block_on(futures::StreamExt::next(rx)).expect("an update")
    }

    fn typed(app: &mut App, s: &str) {
        let _ = app.key(&Key::Character(s.into()), Modifiers::empty(), Some(s));
    }

    #[test]
    fn typing_on_a_cell_edits_it_and_the_derived_cells_follow() {
        let (mut app, mut rx) = live(revenue_model());
        // Quantity (100) at Time=2025 (row 0), Product=WidgetA (col 0).
        typed(&mut app, "7");
        assert_eq!(app.editing, Some((Cell::default(), "7".into())));
        let _ = cosmic::Application::update(&mut app, Message::EditText("75".into()));
        let _ = cosmic::Application::update(&mut app, Message::EditCommit);
        assert!(app.editing.is_none());
        assert_eq!(app.cursor, Cell { row: 1, col: 0 }, "Enter moves down");
        assert_eq!(app.pending, 1);
        let u = next(&mut rx);
        app.apply(u);
        assert_eq!(app.pending, 0);
        assert_eq!(app.status, "saved");
        let k: improv_engine::CoordKey = [(1, 10), (2, 20)].into_iter().collect();
        let rev = sheet::value(&app.model, &app.snapshot, MeasureId(102), &k);
        assert_eq!(
            rev,
            Some(improv_engine::CellValue::num(750.0)),
            "Revenue = 10 x 75"
        );
        let q = sheet::value(&app.model, &app.snapshot, MeasureId(100), &k);
        assert_eq!(q, Some(improv_engine::CellValue::num(75.0)));
    }

    /// What is typed in a cell is stored there when the user turns to another
    /// measure, layout, formula or cell without pressing Enter. A refused
    /// text keeps its editor, and nothing moves under it.
    #[test]
    fn turning_elsewhere_stores_the_text_where_it_was_typed() {
        let q = MeasureId(100);
        let cell = |t, p| -> improv_engine::CoordKey { [(1, t), (2, p)].into_iter().collect() };
        for leave in [
            Message::ShowMeasure(1),
            Message::Transpose,
            Message::EditFormula(0),
            Message::Grab(CategoryId(1)),
            Message::ToggleChart,
            Message::Sheet(sheet::Event::Clicked(Cell { row: 1, col: 1 })),
        ] {
            let (mut app, mut rx) = live(revenue_model());
            app.cursor = Cell { row: 0, col: 1 };
            typed(&mut app, "7");
            send(&mut app, leave.clone());
            assert!(app.editing.is_none(), "{leave:?}");
            assert_eq!(app.pending, 1, "{leave:?} stored nothing");
            let u = next(&mut rx);
            let Update::Edited(cells, ..) = &u else {
                panic!("{leave:?}: {u:?}")
            };
            assert_eq!(
                (cells[0].measure, &cells[0].at),
                (q, &cell(10, 21)),
                "{leave:?}"
            );
            app.apply(u);
        }
        let (mut app, _rx) = live(revenue_model());
        typed(&mut app, "x");
        send(&mut app, Message::ShowMeasure(1));
        assert_eq!(app.editing, Some((Cell::default(), "x".into())));
        assert_eq!(app.layout.as_ref().map(|l| l.measure), Some(q));
        assert!(app.status.contains("not a number"), "{}", app.status);
        // Opened and left as it was: nothing to store.
        let _ = cosmic::Application::on_escape(&mut app);
        let _ = app.begin_edit(None);
        send(&mut app, Message::ShowMeasure(1));
        assert_eq!((app.pending, app.editing.is_none()), (0, true));
    }

    #[test]
    fn a_bad_entry_keeps_the_editor_and_says_why() {
        let (mut app, _rx) = live(revenue_model());
        typed(&mut app, "x");
        let _ = cosmic::Application::update(&mut app, Message::EditCommit);
        assert!(app.status.contains("not a number"), "{}", app.status);
        assert_eq!(app.editing, Some((Cell::default(), "x".into())));
        // Escape closes it unsaved.
        let _ = cosmic::Application::on_escape(&mut app);
        assert!(app.editing.is_none());
        assert_eq!(app.pending, 0);
    }

    #[test]
    fn delete_clears_a_cell_and_derived_cells_refuse_entry() {
        let (mut app, mut rx) = live(revenue_model());
        let _ = app.key(&Key::Named(Named::Delete), Modifiers::empty(), None);
        let u = next(&mut rx);
        app.apply(u);
        let k: improv_engine::CoordKey = [(1, 10), (2, 20)].into_iter().collect();
        assert_eq!(
            sheet::value(&app.model, &app.snapshot, MeasureId(100), &k),
            None
        );
        // Revenue is derived: Enter refuses to open an editor.
        app.show(MeasureId(102));
        let _ = app.key(&Key::Named(Named::Enter), Modifiers::empty(), None);
        assert!(app.editing.is_none());
        assert!(app.status.contains("computed"), "{}", app.status);
    }

    #[test]
    fn ctrl_keys_are_not_typed_into_a_cell() {
        // Ctrl+C copies: on Windows, to the session's clipboard.
        #[cfg(windows)]
        let _one = CLIPBOARD.lock();
        let (mut app, _rx) = live(revenue_model());
        let _ = app.key(&Key::Character("c".into()), Modifiers::CTRL, Some("c"));
        assert!(app.editing.is_none());
    }

    fn send(app: &mut App, m: Message) {
        let _ = cosmic::Application::update(app, m);
    }

    #[test]
    fn a_formula_edit_recomputes_and_lists_as_typed() {
        let (mut app, mut rx) = live(revenue_model());
        send(&mut app, Message::EditFormula(0));
        assert_eq!(
            app.formula.as_ref().map(|f| f.text.as_str()),
            Some("Price * Quantity")
        );
        send(
            &mut app,
            Message::FormulaText("Price * Quantity * 2".into()),
        );
        send(&mut app, Message::FormulaCommit);
        let u = next(&mut rx);
        app.apply(u);
        assert!(app.formula.is_none(), "closed once applied");
        assert_eq!(app.status, "recalculated");
        let k: improv_engine::CoordKey = [(1, 10), (2, 20)].into_iter().collect();
        let rev = sheet::value(&app.model, &app.snapshot, MeasureId(102), &k);
        assert_eq!(rev, Some(improv_engine::CellValue::num(2000.0)));
        let rows = crate::formulas::rows(&app.model, &app.locale);
        assert_eq!(rows[0].text, "Price * Quantity * 2");
    }

    /// A formula edited to range over other categories shows its cells (they
    /// were blank), and the grid takes its new shape; undo brings both back.
    #[test]
    fn an_edited_formula_gives_its_measure_the_new_shape() {
        let (mut app, mut rx) = live(revenue_model());
        app.show(MeasureId(102));
        let shown = |app: &App| {
            app.grid
                .as_ref()
                .map_or(vec![], |g| {
                    (0..g.rows.len())
                        .map(|r| (0..g.cols.len()).map(|c| (r, c)).collect::<Vec<_>>())
                        .collect()
                })
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|(r, c)| {
                            let k = app.grid.as_ref().unwrap().key(r, c).unwrap();
                            sheet::value(&app.model, &app.snapshot, MeasureId(102), &k)
                                .map_or(String::new(), |v| v.to_string())
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };
        let before = vec![vec!["1000", "1000"], vec!["1200", "1600"]];
        assert_eq!(shown(&app), before);
        send(&mut app, Message::EditFormula(0));
        let text = "SUM(Quantity OVER Time)".into();
        send(&mut app, Message::FormulaText(text));
        round(&mut app, &mut rx, Message::FormulaCommit);
        assert_eq!(app.status, "recalculated");
        assert_eq!(shown(&app), vec![vec!["220"], vec!["130"]]);
        round(&mut app, &mut rx, Message::Undo);
        assert_eq!(shown(&app), before);
    }

    #[test]
    fn a_misspelled_name_is_underlined_and_nothing_is_sent() {
        let (mut app, _rx) = live(revenue_model());
        send(&mut app, Message::EditFormula(0));
        send(&mut app, Message::FormulaText("Price * Quantty".into()));
        // No completion for a misspelling, so Enter commits (and refuses).
        assert!(app.completions().is_empty());
        send(&mut app, Message::FormulaCommit);
        let f = app.formula.as_ref().expect("still open");
        let d = f.error.as_ref().expect("located");
        assert_eq!(d.span, Some(8..15));
        assert_eq!(app.pending, 0, "nothing sent");
    }

    #[test]
    fn a_formula_that_does_not_build_is_located_and_the_editor_stays() {
        let (mut app, _rx) = live(revenue_model());
        send(&mut app, Message::EditFormula(0));
        // A cycle is refused here, before the service is asked.
        send(&mut app, Message::FormulaText("Revenue + 1".into()));
        send(&mut app, Message::FormulaCommit);
        let error = |app: &App| app.formula.as_ref().and_then(|f| f.error.clone());
        assert!(error(&app).is_some(), "still open, with the reason");
        assert_eq!(app.pending, 0);
        // One only the service finds comes back to the same place.
        send(&mut app, Message::FormulaText("Price * 2".into()));
        assert_eq!(error(&app), None);
        app.apply(Update::Failed("compile error: Price is out".into()));
        assert_eq!(error(&app).and_then(|d| d.span), Some(0..5));
    }

    #[test]
    fn completion_offers_names_and_enter_takes_the_first() {
        let (mut app, _rx) = live(revenue_model());
        send(&mut app, Message::EditFormula(0));
        send(&mut app, Message::FormulaText("Price * Qua".into()));
        let c = app.completions();
        assert_eq!(c.first().map(|c| c.insert.as_str()), Some("Quantity"));
        send(&mut app, Message::FormulaCommit);
        assert_eq!(app.formula.as_ref().unwrap().text, "Price * Quantity");
        assert_eq!(app.pending, 0, "Enter completed, it did not commit");
        // A function completes to its call.
        send(&mut app, Message::FormulaText("ROU".into()));
        send(&mut app, Message::Complete(0));
        assert!(
            app.formula.as_ref().unwrap().text.starts_with("ROUND"),
            "{:?}",
            app.formula
        );
        let _ = cosmic::Application::on_escape(&mut app);
        assert!(app.formula.is_none());
    }

    #[test]
    fn dragging_a_tile_pivots_without_touching_formulas() {
        let (mut app, _rx) = live(revenue_model());
        // Quantity: Time on rows, Product on columns.
        app.show(MeasureId(100));
        let before = app.model.measures.clone();
        // Drag Product (2) to the start of Rows.
        send(&mut app, Message::Grab(CategoryId(2)));
        send(&mut app, Message::Hover(Axis::Rows, 0));
        send(&mut app, Message::Drop);
        let l = app.layout.as_ref().unwrap();
        assert_eq!(l.row_cats(), &[CategoryId(2), CategoryId(1)]);
        assert!(l.col_cats().is_empty());
        assert_eq!(app.grid.as_ref().unwrap().rows.len(), 4, "2 x 2 rows");
        assert_eq!(app.model.measures, before, "no formula touched");
        assert!(app.held.is_none());
        // Release outside any strip: nothing moves.
        send(&mut app, Message::Grab(CategoryId(1)));
        send(&mut app, Message::Release);
        assert!(app.held.is_none());
        assert_eq!(app.layout.as_ref().unwrap().row_cats().len(), 2);
    }

    #[test]
    fn a_page_shows_the_item_picked_and_an_empty_axis_is_refused() {
        // A third category, on the pages.
        let mut m = revenue_model();
        m.add_category(CategoryId(3), "Scenario");
        m.add_item(ItemId(30), CategoryId(3), "Plan");
        m.add_item(ItemId(31), CategoryId(3), "Actual");
        if let Some(q) = m.measures.get_mut(&MeasureId(100)) {
            q.categories.push(CategoryId(3));
        }
        let (mut app, _rx) = live(m);
        app.show(MeasureId(100));
        assert_eq!(app.layout.as_ref().unwrap().page_items, vec![ItemId(30)]);
        send(&mut app, Message::Page(0, 1));
        assert_eq!(app.layout.as_ref().unwrap().page_items, vec![ItemId(31)]);
        let k = app.grid.as_ref().unwrap().key(0, 0).unwrap();
        assert_eq!(k.as_slice(), &[(1, 10), (2, 20), (3, 31)]);
        // Time to the pages would leave the rows empty: refused.
        send(&mut app, Message::Grab(CategoryId(1)));
        send(&mut app, Message::Hover(Axis::Pages, 1));
        send(&mut app, Message::Drop);
        assert_eq!(app.layout.as_ref().unwrap().row_cats(), &[CategoryId(1)]);
        assert!(app.status.contains("need a category"), "{}", app.status);
        send(&mut app, Message::Transpose);
        assert_eq!(app.layout.as_ref().unwrap().row_cats(), &[CategoryId(2)]);
    }

    #[test]
    fn a_saved_view_reopens_its_layout() {
        let (mut app, mut rx) = live(revenue_model());
        app.show(MeasureId(100));
        send(&mut app, Message::Transpose);
        let pivoted = app.layout.clone();
        send(&mut app, Message::SaveView);
        assert_eq!(app.status, "name the view first");
        send(&mut app, Message::ViewName("By product".into()));
        send(&mut app, Message::SaveView);
        assert_eq!(app.pending, 1);
        let u = next(&mut rx);
        app.apply(u);
        assert_eq!(
            pivot::views(&app.model),
            vec![(improv_core_model::ViewId(1), "By product".into())]
        );
        // Elsewhere, then back through the view.
        app.show(MeasureId(102));
        send(&mut app, Message::OpenView(0));
        assert_eq!(app.layout, pivoted);
        // Saving the same name replaces it.
        send(&mut app, Message::ViewName("By product".into()));
        send(&mut app, Message::SaveView);
        let u = next(&mut rx);
        app.apply(u);
        assert_eq!(app.model.views.len(), 1);
    }

    /// A view the CLI saved (`improv save-view … --rows Product,Time
    /// --cols Scenario`, the GUI screenshot's fixture) opens as saved.
    #[test]
    fn a_view_from_another_front_end_opens() {
        let mut m = revenue_model();
        m.add_view(improv_core_model::View {
            id: improv_core_model::ViewId(1),
            name: improv_core_model::Name("Revenue by product".into()),
            measure: MeasureId(102),
            axis_order: vec![CategoryId(2), CategoryId(1)],
            n_rows: 1,
            n_cols: 1,
            page_items: vec![],
            filters: vec![],
            rect: Default::default(),
            placements: vec![],
        });
        let mut app = opened(m, 10, 5);
        send(&mut app, Message::OpenView(0));
        let l = app.layout.as_ref().unwrap();
        assert_eq!(
            (l.measure, l.row_cats(), l.col_cats()),
            (MeasureId(102), &[CategoryId(2)][..], &[CategoryId(1)][..])
        );
    }

    #[test]
    fn a_copied_range_is_values_and_a_table_with_headers() {
        // On Windows the copy writes the session's clipboard.
        #[cfg(windows)]
        let _one = CLIPBOARD.lock();
        let (mut app, _rx) = live(revenue_model());
        app.show(MeasureId(100));
        let _ = app.key(&Key::Named(Named::ArrowDown), Modifiers::SHIFT, None);
        let _ = app.key(&Key::Named(Named::ArrowRight), Modifiers::SHIFT, None);
        let v = app.selection_text(false);
        assert_eq!(v, vec![vec!["100", "50"], vec!["120", "80"]]);
        let h = app.selection_text(true);
        assert_eq!(h[0], vec!["", "WidgetA", "WidgetB"]);
        assert_eq!(h[1][0], "2025");
        let _ = app.copy();
        assert_eq!(app.status, "copied 2 × 2");
    }

    #[test]
    fn a_paste_is_one_edit_from_the_cursor_and_clipped_to_the_grid() {
        let (mut app, mut rx) = live(revenue_model());
        app.show(MeasureId(100));
        let _ = app.key(&Key::Named(Named::ArrowRight), Modifiers::empty(), None);
        // 2 x 2 at (0, 1): the second column falls off the 2-column grid.
        let cells = crate::clip::from_tsv("7\t99\n8\t99\n");
        send(&mut app, Message::Pasted(Some(crate::clip::Pasted(cells))));
        assert_eq!(app.pending, 1);
        let u = next(&mut rx);
        app.apply(u);
        let g = app.grid.as_ref().unwrap();
        let at = |r, c| {
            sheet::value(
                &app.model,
                &app.snapshot,
                MeasureId(100),
                &g.key(r, c).unwrap(),
            )
        };
        assert_eq!(at(0, 1), Some(improv_engine::CellValue::num(7.0)));
        assert_eq!(at(1, 1), Some(improv_engine::CellValue::num(8.0)));
        assert_eq!(
            at(0, 0),
            Some(improv_engine::CellValue::num(100.0)),
            "untouched"
        );
    }

    /// Windows: Ctrl+C puts the range on the real clipboard as text and as
    /// "HTML Format", and Ctrl+V reads it back (the HTML) into other cells.
    /// The clipboard is the session's: tests that touch it run one at a time.
    #[cfg(windows)]
    #[test]
    fn copy_and_paste_go_through_the_windows_clipboard_as_text_and_html() {
        let _one = CLIPBOARD.lock();
        let mut m = revenue_model();
        // A header that is not ASCII: CF_HTML's offsets count its bytes.
        m.add_item(ItemId(20), CategoryId(2), "Größe – €");
        let (mut app, mut rx) = live(m);
        app.show(MeasureId(100));
        // Quantity's first column, 100 and 120.
        let _ = app.key(&Key::Named(Named::ArrowDown), Modifiers::SHIFT, None);
        let _ = app.key(&Key::Character("c".into()), Modifiers::CTRL, Some("c"));
        assert_eq!(app.status, "copied 2 × 1");
        // What another application sees: both formats.
        let text: String = clipboard_win::get_clipboard_string().unwrap();
        assert_eq!(text, "100\n120");
        let cf = clipboard_win::formats::Html::new().unwrap();
        let html: String = clipboard_win::get_clipboard(cf).unwrap();
        assert!(html.contains("<th>Größe – €</th>"), "{html}");
        assert!(html.contains("<th>2025</th><td>100</td>"), "{html}");
        // Pasted at the top of column 2: the HTML's values only, not its
        // headers.
        let _ = app.key(&Key::Named(Named::ArrowUp), Modifiers::empty(), None);
        let _ = app.key(&Key::Named(Named::ArrowRight), Modifiers::empty(), None);
        assert_eq!(app.cursor, Cell { row: 0, col: 1 });
        let task = app.key(&Key::Character("v".into()), Modifiers::CTRL, Some("v"));
        for m in messages(task) {
            send(&mut app, m);
        }
        let u = next(&mut rx);
        app.apply(u);
        let g = app.grid.as_ref().unwrap();
        let at = |r, c| {
            sheet::value(
                &app.model,
                &app.snapshot,
                MeasureId(100),
                &g.key(r, c).unwrap(),
            )
        };
        assert_eq!(at(0, 1), Some(improv_engine::CellValue::num(100.0)));
        assert_eq!(at(1, 1), Some(improv_engine::CellValue::num(120.0)));
    }

    /// Windows: what another application wrote, text only, pastes as TSV.
    #[cfg(windows)]
    #[test]
    fn plain_text_from_another_application_pastes() {
        let _one = CLIPBOARD.lock();
        clipboard_win::set_clipboard_string("7\t8").unwrap();
        let (mut app, _rx) = live(revenue_model());
        app.show(MeasureId(100));
        let task = app.key(&Key::Character("v".into()), Modifiers::CTRL, Some("v"));
        let got = messages(task);
        assert!(
            matches!(&got[..], [Message::Pasted(Some(p))] if p.0 == vec![vec!["7".to_string(), "8".to_string()]]),
            "{got:?}"
        );
    }

    #[cfg(windows)]
    static CLIPBOARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The messages a task yields at once (a task that waits yields none).
    #[cfg(windows)]
    fn messages(task: Task<Message>) -> Vec<Message> {
        use futures::StreamExt as _;
        let Some(stream) = cosmic::iced::runtime::task::into_stream(task) else {
            return Vec::new();
        };
        futures::executor::block_on(stream.collect::<Vec<_>>())
            .into_iter()
            .filter_map(|a| match a {
                cosmic::iced::runtime::Action::Output(cosmic::Action::App(m)) => Some(m),
                _ => None,
            })
            .collect()
    }

    /// Windows: cells dropped from another application paste at the cell
    /// under the drop, as one change; off the grid, nothing. (The drop
    /// target's side, from OLE to the message: `win`'s tests.)
    #[cfg(windows)]
    #[test]
    fn cells_dropped_on_the_grid_paste_at_the_drop_cell() {
        let (mut app, mut rx) = live(revenue_model());
        app.show(MeasureId(100));
        // The grid sits at (10, 100) in the window.
        app.bounds.x = 10.0;
        app.bounds.y = 100.0;
        // Over the second row, second column: (1, 1).
        let at = cosmic::iced::Point::new(
            10.0 + sheet::HEAD_W + sheet::COL_W + 3.0,
            100.0 + sheet::ROW_H * 2.0 + 3.0,
        );
        send(&mut app, Message::DroppedCells(at, vec![vec!["42".into()]]));
        assert_eq!(app.cursor, Cell { row: 1, col: 1 });
        assert_eq!(app.pending, 1);
        let u = next(&mut rx);
        app.apply(u);
        let g = app.grid.as_ref().unwrap();
        let k = g.key(1, 1).unwrap();
        assert_eq!(
            sheet::value(&app.model, &app.snapshot, MeasureId(100), &k),
            Some(improv_engine::CellValue::num(42.0))
        );
        // On a header, or outside the grid: refused.
        app.drop_cells(cosmic::iced::Point::new(12.0, 102.0), &[vec!["1".into()]]);
        assert_eq!(app.pending, 0);
        assert!(app.status.contains("on a cell"), "{}", app.status);
        app.drop_cells(cosmic::iced::Point::new(5.0, 5.0), &[vec!["1".into()]]);
        assert_eq!(app.pending, 0);
    }

    #[test]
    fn a_paste_with_a_bad_cell_changes_nothing() {
        let (mut app, _rx) = live(revenue_model());
        app.show(MeasureId(100));
        let cells = crate::clip::from_tsv("1\tx");
        send(&mut app, Message::Pasted(Some(crate::clip::Pasted(cells))));
        assert_eq!(app.pending, 0);
        assert!(app.status.contains("row 1, column 2"), "{}", app.status);
        send(&mut app, Message::Pasted(None));
        assert_eq!(app.status, "nothing to paste");
        // Derived: refused.
        app.show(MeasureId(102));
        app.paste(&[vec!["1".into()]]);
        assert!(app.status.contains("computed"));
    }

    #[test]
    fn save_as_then_open_moves_the_window_to_the_new_store() {
        let dir = std::env::temp_dir().join(format!("improv-cosmic-o{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let to = dir.join("saved.db").to_string_lossy().into_owned();
        let (mut app, mut rx) = live(revenue_model());
        send(&mut app, Message::Chosen(true, Some(to.clone())));
        let u = next(&mut rx);
        app.apply(u);
        assert_eq!(app.status, format!("saved as {to}"));
        assert_eq!(app.title(), "saved.db — Improv");
        // Cancelled: nothing.
        send(&mut app, Message::Chosen(false, None));
        // Open it (a dropped file opens the same way). Its updates arrive on a
        // subscription of their own: iced ignores one it already runs.
        let id = |app: &App| {
            use std::hash::{Hash as _, Hasher as _};
            let mut h = std::hash::DefaultHasher::new();
            app.updates.hash(&mut h);
            h.finish()
        };
        let before = id(&app);
        let _ = app.open_store(to.clone());
        assert_ne!(id(&app), before);
        assert_eq!(app.status, "Loading…");
        let u = futures::executor::block_on(async {
            let mut rx = app.updates.0.lock().unwrap().take().unwrap();
            futures::StreamExt::next(&mut rx).await
        });
        app.apply(u.unwrap());
        assert_eq!(app.measures.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Whether `task` ends the program.
    fn exits(task: Task<Message>) -> bool {
        use cosmic::iced::runtime::{task::into_stream, Action};
        let Some(s) = into_stream(task) else {
            return false;
        };
        futures::executor::block_on_stream(s).any(|a| matches!(a, Action::Exit))
    }

    /// Closing waits for the change on its way, then closes; the store has it.
    #[test]
    fn closing_waits_for_the_last_change() {
        let path = std::env::temp_dir().join(format!("improv-cosmic-q{}.db", std::process::id()));
        let db = path.to_string_lossy().into_owned();
        let mut store = improv_store::Store::open(&db).unwrap();
        store.save_model(&revenue_model()).unwrap();
        drop(store);
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let mut app = App::with_service(Core::default(), db.clone(), Box::new(Idle));
        app.service = service::spawn(Box::new(LocalService::new(db.clone())), tx);
        app.apply(next(&mut rx));
        // Typed, and closed without Enter.
        typed(&mut app, "7");
        let update = cosmic::Application::update;
        assert!(!exits(update(&mut app, Message::Close)), "not saved yet");
        assert_eq!(app.pending, 1);
        assert!(exits(update(&mut app, Message::Service(next(&mut rx)))));
        let back = improv_store::Store::open(&db)
            .unwrap()
            .load_model()
            .unwrap();
        let at = improv_engine::decode_coord(&[(1, 10), (2, 20)].into_iter().collect());
        let seven = improv_core_model::Value::Number(7.0);
        assert_eq!(back.input(MeasureId(100), &at), Some(&seven));
        for f in ["db", "db-wal", "db-shm"] {
            let _ = std::fs::remove_file(path.with_extension(f));
        }
    }

    /// Closing asks when something would be lost: a model in memory, a change
    /// the store refused, a text the cell refuses, a save that hangs.
    #[test]
    fn closing_asks_before_it_loses_changes() {
        let update = cosmic::Application::update;
        let asks = |app: &App| match &app.leaving {
            Some((_, Some(why))) => why.clone(),
            other => panic!("{other:?}"),
        };
        let (mut app, mut rx) = live(revenue_model());
        assert!(exits(update(&mut app, Message::Close)), "nothing to lose");
        typed(&mut app, "7");
        round(&mut app, &mut rx, Message::EditCommit);
        assert!(!exits(update(&mut app, Message::Close)));
        assert!(asks(&app).contains("in memory"));
        assert!(cosmic::Application::dialog(&app).is_some());
        send(&mut app, Message::Stay);
        assert!(cosmic::Application::dialog(&app).is_none());
        // In a store, but the last change is not.
        app.target = "/x.db".into();
        app.apply(Update::Edited(
            Arc::new(vec![]),
            Arc::default(),
            Some("not saved: the disk is full".into()),
        ));
        assert!(!exits(update(&mut app, Message::Close)));
        assert!(asks(&app).contains("disk is full"));
        app.apply(Update::Edited(Arc::new(vec![]), Arc::default(), None));
        app.leaving = None;
        typed(&mut app, "x");
        assert!(!exits(update(&mut app, Message::Close)));
        assert!(asks(&app).contains("not a number"));
        let _ = cosmic::Application::on_escape(&mut app);
        let _ = cosmic::Application::on_escape(&mut app);
        assert!(app.leaving.is_none() && app.editing.is_none());
        app.pending = 1;
        send(&mut app, Message::Close);
        assert_eq!(app.leaving, Some((Leave::Close, None)), "it waits");
        assert!(!exits(update(&mut app, Message::Close)));
        assert!(asks(&app).contains("still being saved"));
        assert!(exits(update(&mut app, Message::LeaveAnyway)));
        // The change it waits for is refused: it stays, and says why.
        app.leaving = Some((Leave::Close, None));
        app.pending = 1;
        let refused = Message::Service(Update::Failed("no".into()));
        assert!(!exits(update(&mut app, refused)));
        assert_eq!((app.leaving.is_none(), app.status.as_str()), (true, "no"));
    }

    /// A file dropped on an unsaved model asks first, then opens.
    #[test]
    fn a_dropped_file_asks_before_it_replaces_an_unsaved_model() {
        let (mut app, mut rx) = live(revenue_model());
        typed(&mut app, "7");
        round(&mut app, &mut rx, Message::EditCommit);
        let other = "/nonexistent-dir-improv/other.db";
        send(&mut app, Message::Dropped(other.into()));
        assert_eq!((app.target.as_str(), app.undo.len()), ("", 1), "kept");
        send(&mut app, Message::LeaveAnyway);
        assert_eq!((app.target.as_str(), app.undo.len()), (other, 0));
    }

    /// Send `m`, then apply what the service answers.
    fn round(
        app: &mut App,
        rx: &mut futures::channel::mpsc::UnboundedReceiver<Update>,
        m: Message,
    ) {
        send(app, m);
        let u = next(rx);
        app.apply(u);
    }

    #[test]
    fn undo_and_redo_cells_and_formulas() {
        let (mut app, mut rx) = live(revenue_model());
        let k: improv_engine::CoordKey = [(1, 10), (2, 20)].into_iter().collect();
        let q = |app: &App| sheet::value(&app.model, &app.snapshot, MeasureId(100), &k);
        let rev = |app: &App| sheet::value(&app.model, &app.snapshot, MeasureId(102), &k);
        use improv_engine::CellValue as V;
        // A cell edit, then a formula.
        typed(&mut app, "7");
        round(&mut app, &mut rx, Message::EditCommit);
        assert_eq!(q(&app), Some(V::num(7.0)));
        send(&mut app, Message::EditFormula(0));
        send(
            &mut app,
            Message::FormulaText("Price * Quantity * 2".into()),
        );
        round(&mut app, &mut rx, Message::FormulaCommit);
        assert_eq!(rev(&app), Some(V::num(140.0)));
        // Undo the formula, then the cell.
        round(&mut app, &mut rx, Message::Undo);
        assert_eq!(rev(&app), Some(V::num(70.0)));
        round(&mut app, &mut rx, Message::Undo);
        assert_eq!(q(&app), Some(V::num(100.0)));
        assert_eq!(rev(&app), Some(V::num(1000.0)));
        send(&mut app, Message::Undo);
        assert_eq!(app.status, "nothing to undo");
        // Redo both, in order.
        round(&mut app, &mut rx, Message::Redo);
        assert_eq!(q(&app), Some(V::num(7.0)));
        round(&mut app, &mut rx, Message::Redo);
        assert_eq!(rev(&app), Some(V::num(140.0)));
        // A new change after an undo drops what redo held.
        round(&mut app, &mut rx, Message::Undo);
        typed(&mut app, "9");
        round(&mut app, &mut rx, Message::EditCommit);
        assert!(app.redo.is_empty());
    }

    #[test]
    fn ctrl_z_undoes_and_a_cleared_cell_comes_back() {
        let (mut app, mut rx) = live(revenue_model());
        let _ = app.key(&Key::Named(Named::Delete), Modifiers::empty(), None);
        let u = next(&mut rx);
        app.apply(u);
        let k: improv_engine::CoordKey = [(1, 10), (2, 20)].into_iter().collect();
        assert_eq!(
            sheet::value(&app.model, &app.snapshot, MeasureId(100), &k),
            None
        );
        let _ = app.key(&Key::Character("z".into()), Modifiers::CTRL, Some("z"));
        let u = next(&mut rx);
        app.apply(u);
        assert_eq!(
            sheet::value(&app.model, &app.snapshot, MeasureId(100), &k),
            Some(improv_engine::CellValue::num(100.0))
        );
        let _ = app.key(
            &Key::Character("Z".into()),
            Modifiers::CTRL | Modifiers::SHIFT,
            Some("Z"),
        );
        assert_eq!(app.pending, 1, "redo sent");
    }

    #[test]
    fn undo_keeps_at_most_its_depth() {
        let mut app = opened(revenue_model(), 10, 5);
        for _ in 0..UNDO_DEPTH + 5 {
            app.record(Step::Cells(vec![]));
        }
        assert_eq!(app.undo.len(), UNDO_DEPTH);
    }

    #[test]
    fn a_failed_open_says_why() {
        let mut app = App::with_service(Core::default(), String::new(), Box::new(Idle));
        app.apply(Update::Failed("no such store".into()));
        assert_eq!(app.status, "no such store");
        assert!(app.grid.is_none());
    }
}
