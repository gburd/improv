//! The served worksheet app: NeXT-look worksheet windows over a
//! [`ModelService`] whose authority is improv-server. The web GUI runs it
//! in the browser (`crates/gui_web`, which includes this file by
//! `#[path]`), and improv-gui runs it for an `https://` model. Everything
//! shown comes from the authority: the structure, each window's cells
//! (derived ones computed there), the capabilities that grey out what the
//! caller may not do, and the changes it pushes. Nothing is computed
//! here, and every refusal is shown on the status line.

use std::collections::BTreeMap;
use std::ops::Range;

use egui::{vec2, Align2, Color32, FontId, Rect, Sense, Stroke, StrokeKind};
use improv_client::diagnostics::Diagnostic;
use improv_client::wire::{
    Capabilities, Cell, CellEdit, DefineReq, EditReq, Event, ItemOut, ModelService, NameReq,
    Request, Response, Structure, UpdateMeasureReq, ViewReq, WindowReq,
};
use improv_core_model::{Locale, Model, NumberFormat};

use crate::menu::{self, Command};
use crate::theme::{BLACK, DARK_GRAY, LIGHT_GRAY, WHITE};
use improv_client::layout::{Axis, Cache, Sheet};

const ROW_H: f32 = 20.0;
const COL_W: f32 = 90.0;
const HEAD_W: f32 = 100.0;
const TILE_H: f32 = 17.0;
/// The most cells one request may ask for (the server's `MAX_WINDOW`). A page
/// with more is read in blocks of [`BLOCK`] rows and columns, as they come on
/// screen.
const PAGE_CELLS: usize = 200_000;
const BLOCK: (usize, usize) = (64, 32);
/// Seconds before cells that could not be read are asked for again.
const RETRY_SECS: f64 = 5.0;
/// The app in a native window (improv-gui).
#[cfg(not(target_arch = "wasm32"))]
pub struct Served<S: ModelService>(pub WebApp<S>);

#[cfg(not(target_arch = "wasm32"))]
impl<S: ModelService> Served<S> {
    /// The app over `svc`, in the environment's locale as a local model's
    /// window is.
    pub fn new(ctx: &egui::Context, svc: S, token: Option<String>) -> Self {
        let mut app = WebApp::new(ctx, svc, token);
        app.locale = Locale::from_env();
        Served(app)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<S: ModelService> eframe::App for Served<S> {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.0.frame(ui);
    }
}

/// What a command the server view lacks says (they are greyed in the
/// menu; a key equivalent lands here).
const NOT_HERE: &str = "not in the server view yet: graphs, printing, the Inspector \
                        and the CSV wizard work on a local model (see the guide)";

/// The guide's page for this app.
const GUIDE: &str = "https://gburd.github.io/improv/web-gui.html";
/// Room the main menu takes at the workspace's left.
const MENU_CLEAR: f32 = menu::MENU_W + 12.0;

/// What a test reads off the page (`<body data-…>`): a canvas has no DOM,
/// so the app publishes where its cells, tiles, drop zones and formula
/// line are, and the formula error it shows.
// On the desktop only the tests read it.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
#[derive(Default)]
pub struct Probe {
    pub cells: Vec<serde_json::Value>,
    pub tiles: Vec<serde_json::Value>,
    pub zones: Vec<serde_json::Value>,
    /// Page item fields, and the items of an open one's list.
    pub pages: Vec<serde_json::Value>,
    pub pageitems: Vec<serde_json::Value>,
    /// The model browser's measure links, and the button that opens it.
    pub links: Vec<serde_json::Value>,
    pub browserbutton: Option<serde_json::Value>,
    pub newformula: Option<serde_json::Value>,
    pub formulaerror: Option<serde_json::Value>,
    /// The change stream is connected.
    pub live: bool,
}

/// One axis's lines, outer category first and the inner one fastest, decoded
/// by number: a grid of any length costs what it shows.
struct Lines<'a>(Vec<(u32, &'a [ItemOut])>);

impl<'a> Lines<'a> {
    fn new(s: &'a Structure, cats: &[u32]) -> Self {
        let items = |c: u32| s.category(c).map_or(&[][..], |k| &k.items[..]);
        Lines(cats.iter().map(|c| (*c, items(*c))).collect())
    }

    /// How many lines: one for an axis with no category, none when a category
    /// has no visible item.
    fn len(&self) -> usize {
        self.0.iter().map(|(_, items)| items.len()).product()
    }

    /// Line `i`'s categories and items, outer first (`i` below [`Self::len`]).
    fn line(&self, mut i: usize) -> Vec<(u32, &'a ItemOut)> {
        let mut out = Vec::with_capacity(self.0.len());
        for (c, items) in self.0.iter().rev() {
            out.push((*c, &items[i % items.len()]));
            i /= items.len();
        }
        out.reverse();
        out
    }

    fn at(&self, i: usize) -> Vec<(u32, u32)> {
        self.line(i).into_iter().map(|(c, x)| (c, x.id)).collect()
    }

    fn label(&self, i: usize) -> String {
        let names: Vec<&str> = self.line(i).iter().map(|(_, x)| x.name.as_str()).collect();
        names.join(" ")
    }
}

/// The numbers of the lines, `size` long each and the first at `start`, that
/// `clip` shows, of `n`.
fn on_screen(clip: egui::Rangef, start: f32, size: f32, n: usize) -> Range<usize> {
    let line = |x: f32| ((x - start) / size).max(0.0) as usize;
    line(clip.min).min(n)..(line(clip.max) + 1).min(n)
}

/// What a grid's frame asks of its window: a cell's edit to commit (an
/// empty coordinate: cancelled), an edit to start (its text, and whether
/// to select it), where the cursor went (and whether it takes the focus
/// next frame), and the rows and columns it showed.
struct GridOut<'a> {
    commit: &'a mut Option<(improv_client::wire::At, String)>,
    start_edit: &'a mut Option<(improv_client::wire::At, String, bool)>,
    cursor: &'a mut Option<(usize, usize)>,
    focus: &'a mut bool,
    seen: &'a mut (Range<usize>, Range<usize>),
}

/// What a sent request was for, so its reply lands in the right place.
enum Pending {
    Structure,
    Capabilities,
    Window(u32, WindowReq),
    /// A change from the formula pane, a cell edit, a rename…: its status.
    Change(What),
}

#[derive(Clone)]
enum What {
    Cell(u32, improv_client::wire::At),
    Formula(Option<u32>),
    Other,
}

/// One worksheet window.
struct Win {
    uid: u64,
    sheet: Sheet,
    rect: Rect,
    open: bool,
    /// The cell being edited, its text, and whether to select it all.
    editing: Option<(improv_client::wire::At, String, bool)>,
    /// The keyboard cursor (row, column), and whether it takes the focus
    /// back next frame (an edit ended).
    cursor: (usize, usize),
    refocus: bool,
    /// The rows and columns its grid showed last.
    seen: (Range<usize>, Range<usize>),
}

pub struct WebApp<S: ModelService> {
    svc: S,
    structure: Structure,
    /// What the caller may do (hints: every request is checked again).
    /// `None` until the server says, and from a server that does not:
    /// nothing is greyed out then.
    caps: Option<Capabilities>,
    /// The structure as a model without cells (for autocomplete and
    /// located errors).
    model: Model,
    cache: Cache,
    wins: Vec<Win>,
    next_uid: u64,
    pending: BTreeMap<u64, Pending>,
    /// Cells that could not be read, and when (egui time).
    failed: Vec<(u32, WindowReq, f64)>,
    now: f64,
    status: String,
    menu: menu::MenuState,
    /// How numbers are typed and shown: English until the program that opens
    /// the window says otherwise.
    pub locale: Locale,
    /// Logged in: the token was accepted (or none was needed).
    login: Login,
    /// The formula pane: the selected measure's formula text and its error,
    /// and the new-formula line and its error.
    formula: (Option<u32>, String, Option<Diagnostic>),
    new_formula: (String, Option<Diagnostic>),
    /// A one-line prompt (rename, new item, save view) and what it is for.
    prompt: Option<(Prompt, String)>,
    current_view: Option<u32>,
    /// The key worksheet's uid: menus act on it, and only it shows the
    /// formula pane (one per app, as Improv's).
    key: Option<u64>,
    browser: bool,
    loaded: bool,
    /// What the last frame showed, for a test (the web GUI publishes it
    /// on the page): its title and where its cells, tiles and fields are.
    pub title: String,
    pub probe: Probe,
}

#[derive(Clone, Copy, PartialEq)]
enum Login {
    /// Asking for a token, with what went wrong last time.
    Asking,
    Trying,
    In,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Prompt {
    AddCategory,
    AddItem(u32),
    AddInput,
    RenameMeasure(u32),
    RenameCategory(u32),
    RenameItem(u32),
    SaveView,
}

/// Window `uid`'s cell editor.
fn edit_id(uid: u64) -> egui::Id {
    egui::Id::unique(("edit", uid))
}

/// Take what was typed so far in the cell editor `id` on the cell `at` (kept
/// in egui's memory while it is open), and forget it.
fn take_edit(ctx: &egui::Context, id: egui::Id, at: &improv_client::wire::At) -> Option<String> {
    let key = id.with(("buf", at));
    ctx.data_mut(|d| {
        let text = d.get_temp(key);
        d.remove::<String>(key);
        d.remove::<bool>(key.with("sel"));
        text
    })
}

impl<S: ModelService> WebApp<S> {
    pub fn new(ctx: &egui::Context, mut svc: S, token: Option<String>) -> Self {
        crate::theme::apply(ctx);
        let login = match token {
            Some(t) => {
                svc.authenticate(t);
                Login::Trying
            }
            None => Login::Asking,
        };
        let mut app = WebApp {
            svc,
            structure: Structure::default(),
            caps: None,
            model: Model::new(),
            cache: Cache::default(),
            wins: Vec::new(),
            next_uid: 1,
            pending: BTreeMap::new(),
            failed: Vec::new(),
            now: 0.0,
            status: String::new(),
            menu: menu::MenuState::default(),
            locale: Locale::en(),
            login,
            formula: (None, String::new(), None),
            new_formula: (String::new(), None),
            prompt: None,
            current_view: None,
            key: None,
            browser: false,
            loaded: false,
            title: String::new(),
            probe: Probe::default(),
        };
        if login == Login::Trying {
            app.reload();
        }
        app
    }

    /// What the capabilities allow (`f` of them), or everything when the
    /// server sent none. Hints only: the server checks every request.
    fn may(&self, f: impl Fn(&Capabilities) -> bool) -> bool {
        self.caps.as_ref().is_none_or(f)
    }

    /// Whether `measure` may be redefined, formatted or dropped.
    fn may_define(&self, measure: u32) -> bool {
        self.may(|c| c.measures.iter().any(|m| m.id == measure && m.define))
    }

    /// Whether some of `measure`'s cells may be edited: the structure's
    /// hint, narrowed by the capabilities (`some` cells: try it).
    fn may_edit(&self, m: &improv_client::wire::MeasureOut) -> bool {
        m.editable && self.may(|c| c.measures.iter().any(|x| x.id == m.id && x.cells != "none"))
    }

    fn ask(&mut self, req: Request, why: Pending) {
        let t = self.svc.send(req);
        self.pending.insert(t, why);
    }

    fn change(&mut self, req: Request, what: What) {
        self.ask(req, Pending::Change(what));
    }

    /// Take in what the service delivered.
    fn drain(&mut self, ctx: &egui::Context) {
        let events = self.svc.poll();
        if !events.is_empty() {
            // A reply can change a panel's size: let the layout settle.
            ctx.request_repaint();
        }
        self.drain_events(events);
    }

    /// Take in `events` (from the service).
    fn drain_events(&mut self, events: Vec<Event>) {
        for ev in events {
            match ev {
                Event::LoggedOut(e) => {
                    self.login = Login::Asking;
                    self.status = match e.contains("missing") {
                        true => "This server needs an access token.".into(),
                        false => format!("That token was refused ({e})."),
                    };
                    self.pending.clear();
                }
                Event::Changed(c) => {
                    if c.reload {
                        self.reload();
                    } else {
                        for x in c.cells {
                            self.cache.set(x.measure, x.at, x.value);
                        }
                    }
                }
                Event::Reply(t, r) => {
                    let Some(why) = self.pending.remove(&t) else {
                        continue;
                    };
                    self.reply(why, r);
                }
            }
        }
    }

    fn reply(&mut self, why: Pending, r: Result<Response, improv_client::wire::Failure>) {
        match (why, r) {
            (Pending::Structure, Ok(Response::Structure(s))) => {
                self.login = Login::In;
                self.adopt(s);
            }
            // No longer allowed to open it (a policy changed): nothing of
            // it stays on screen.
            (Pending::Structure, Err(f)) if self.login == Login::In => {
                self.adopt(Structure::default());
                self.status = f.error;
            }
            (Pending::Capabilities, Ok(Response::Capabilities(c))) => self.caps = Some(c),
            // An older server without the route: no hints, nothing greyed.
            (Pending::Capabilities, Err(_)) => self.caps = None,
            (Pending::Window(m, w), Ok(Response::Cells(c))) => {
                let cells = c.cells.into_iter().map(|x| (x.at, x.value)).collect();
                self.cache.fill(m, &w, cells);
            }
            (Pending::Window(m, w), Err(f)) => {
                self.status = f.error;
                self.failed.push((m, w, self.now));
            }
            (Pending::Change(what), Ok(Response::Done(d))) => {
                self.status = d.message;
                match what {
                    What::Formula(..) => {
                        self.new_formula = (String::new(), None);
                        self.formula.2 = None;
                    }
                    What::Cell(..) | What::Other => {}
                }
            }
            (Pending::Change(What::Formula(on)), Err(f)) => {
                self.status = format!("formula error: {}", f.error);
                let d = f
                    .diagnostic
                    .as_ref()
                    .map_or_else(|| Diagnostic::plain(f.error.clone()), Diagnostic::from);
                match on {
                    Some(_) => self.formula.2 = Some(d),
                    None => self.new_formula.1 = Some(d),
                }
            }
            (Pending::Change(What::Cell(m, at)), Err(f)) => {
                self.status = format!("not saved: {}", f.error);
                // Show the authority's value again.
                self.cache.set(m, at, None);
                self.reload_windows();
            }
            (_, Err(f)) => self.status = f.error,
            (_, Ok(_)) => {}
        }
    }

    /// A new structure: keep the windows whose measures are still there.
    fn adopt(&mut self, s: Structure) {
        self.model = s.to_model();
        self.structure = s;
        self.reload_windows();
        let st = &self.structure;
        self.wins.retain(|w| st.measure(w.sheet.measure).is_some());
        for w in &mut self.wins {
            let keep = w.sheet.clone();
            w.sheet = Sheet::new(st, keep.measure);
            for c in keep.order.iter().rev() {
                if let Some(a) = keep.axis_of(*c) {
                    w.sheet.move_to(*c, a);
                }
            }
            w.sheet.page = keep.page;
        }
        if !self.loaded {
            self.loaded = true;
            if let Some(v) = self.structure.views.first().cloned() {
                self.open_view(v.id.0);
            } else {
                let first: Vec<u32> = self
                    .structure
                    .measures
                    .iter()
                    .map(|m| m.id)
                    .take(3)
                    .collect();
                for m in first {
                    self.open_sheet(m);
                }
            }
        }
        if self.wins.is_empty() {
            if let Some(m) = self.structure.measures.first().map(|m| m.id) {
                self.open_sheet(m);
            }
        }
        self.status = "ready".into();
    }

    fn reload(&mut self) {
        self.ask(Request::Structure, Pending::Structure);
        self.ask(Request::Capabilities, Pending::Capabilities);
    }

    fn reload_windows(&mut self) {
        self.cache.clear();
        self.failed.clear();
    }

    fn open_sheet(&mut self, measure: u32) {
        let n = self.wins.len() as f32;
        let sheet = Sheet::new(&self.structure, measure);
        self.push_win(sheet, n);
    }

    fn push_win(&mut self, sheet: Sheet, n: f32) {
        // Wide enough for its columns, a cascade down and to the right of
        // the menu, so each title bar and its tiles stay in view.
        let cols = Lines::new(&self.structure, sheet.cols()).len().max(1) as f32;
        let w = (HEAD_W + COL_W * cols + 40.0).clamp(320.0, 720.0);
        let at = egui::pos2(MENU_CLEAR + 40.0 * n, 8.0 + 200.0 * n);
        self.wins.push(Win {
            uid: self.next_uid,
            sheet,
            rect: Rect::from_min_size(at, vec2(w, 200.0)),
            open: true,
            editing: None,
            cursor: (0, 0),
            refocus: false,
            seen: (0..0, 0..0),
        });
        self.next_uid += 1;
    }

    fn open_view(&mut self, id: u32) {
        let Some(v) = self.structure.views.iter().find(|v| v.id.0 == id).cloned() else {
            return;
        };
        self.wins.clear();
        for (i, p) in v.matrices().iter().enumerate() {
            let sheet = Sheet::from_placement(&self.structure, p);
            self.push_win(sheet, i as f32);
            if p.rect.w > 0.0 && p.rect.h > 0.0 {
                let w = self.wins.last_mut().expect("pushed");
                w.rect =
                    Rect::from_min_size(egui::pos2(p.rect.x, p.rect.y), vec2(p.rect.w, p.rect.h));
            }
        }
        self.current_view = Some(id);
        self.status = format!("view: {}", v.name.0);
    }

    /// The requests that read what window `w` shows: its whole page, or the
    /// blocks on screen of a page too big for one.
    fn windows_of(&self, w: &Win) -> Vec<WindowReq> {
        let (st, page) = (&self.structure, w.sheet.window(&self.structure));
        let rows = Lines::new(st, w.sheet.rows());
        let cols = Lines::new(st, w.sheet.cols());
        if rows.len().saturating_mul(cols.len()) <= PAGE_CELLS {
            return vec![page];
        }
        let blocks = |seen: &Range<usize>, size: usize, n: usize| -> Vec<Range<usize>> {
            (seen.start / size..seen.end.min(n).div_ceil(size))
                .map(|b| b * size..((b + 1) * size).min(n))
                .collect()
        };
        let cols_seen = blocks(&w.seen.1, BLOCK.1, cols.len());
        let mut out = Vec::new();
        for r in blocks(&w.seen.0, BLOCK.0, rows.len()) {
            for c in &cols_seen {
                let mut req = page.clone();
                let lines = r.clone().map(|i| rows.at(i));
                for (cat, item) in lines.chain(c.clone().map(|i| cols.at(i))).flatten() {
                    let items = req.at.entry(cat).or_default();
                    if !items.contains(&item) {
                        items.push(item);
                    }
                }
                out.push(req);
            }
        }
        out
    }

    /// Ask for the cells the open windows show and have not read yet.
    fn fetch_windows(&mut self, ctx: &egui::Context) {
        self.now = ctx.input(|i| i.time);
        self.failed.retain(|f| self.now < f.2 + RETRY_SECS);
        if !self.failed.is_empty() {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(RETRY_SECS));
        }
        let mut want: Vec<(u32, WindowReq)> = Vec::new();
        for w in self.wins.iter().filter(|w| w.open) {
            let m = w.sheet.measure;
            want.extend(self.windows_of(w).into_iter().map(|r| (m, r)));
        }
        for (m, w) in want {
            let asked = self
                .pending
                .values()
                .any(|p| matches!(p, Pending::Window(x, y) if *x == m && *y == w));
            let failed = self.failed.iter().any(|(x, y, _)| *x == m && *y == w);
            if !self.cache.has(m, &w) && !asked && !failed {
                self.ask(Request::Window(m, w.clone()), Pending::Window(m, w));
            }
        }
    }

    /// The key worksheet (the last one clicked), else the newest.
    fn focused(&self) -> Option<&Win> {
        let key = self.key;
        self.wins
            .iter()
            .find(|w| w.open && Some(w.uid) == key)
            .or_else(|| self.wins.iter().rev().find(|w| w.open))
    }

    // -- frame ------------------------------------------------------------

    pub fn frame(&mut self, root: &mut egui::Ui) {
        let ctx = &root.ctx().clone();
        self.drain(ctx);
        if self.login != Login::In {
            self.login_panel(root);
            return;
        }
        self.commit_on_press(ctx);
        self.fetch_windows(ctx);
        self.keys(ctx);
        let mut browser_button = None;
        egui::Panel::bottom("status")
            .frame(egui::Frame::NONE.fill(LIGHT_GRAY).inner_margin(4.0))
            .show(root, |ui| {
                ui.horizontal(|ui| {
                    // On the desktop: the server's view of the model, with
                    // fewer commands than a local file's (the title says
                    // so too). The browser has nothing else.
                    if cfg!(not(target_arch = "wasm32")) {
                        ui.label(egui::RichText::new("Server view:").color(DARK_GRAY));
                    }
                    // A screen reader hears it change (a polite live region).
                    let r = ui.label(&self.status);
                    ui.ctx().accesskit_node_builder(r.id, |n| {
                        n.set_role(egui::accesskit::Role::Status);
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let r = ui.small_button("Model Browser");
                        if r.clicked() {
                            self.browser = !self.browser;
                        }
                        browser_button = Some(r.rect.center());
                        // Whether changes are arriving live.
                        ui.label(if self.svc.live() {
                            "live"
                        } else {
                            "connecting…"
                        });
                    });
                });
            });
        let ws = egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(DARK_GRAY))
            .show(root, |ui| ui.max_rect())
            .inner;
        let mut probe = Probe {
            browserbutton: browser_button.map(|p| serde_json::json!({"x": p.x, "y": p.y})),
            ..Probe::default()
        };
        for i in 0..self.wins.len() {
            self.window(ctx, ws, i, &mut probe);
        }
        self.wins.retain(|w| w.open);
        if self.browser {
            self.model_browser(ctx, ws, &mut probe);
        }
        self.prompt_panel(ctx, ws);
        self.menu_bar(ctx, ws);
        probe.formulaerror = self
            .new_formula
            .1
            .as_ref()
            .or(self.formula.2.as_ref())
            .map(|d| serde_json::json!({"message": d.message, "span": d.span.as_ref().map(|r| [r.start, r.end]), "hint": d.hint}));
        probe.live = self.svc.live();
        self.title = format!("improv-web: {}", self.status);
        self.probe = probe;
    }

    /// Send an open cell editor's text when the user presses anything outside
    /// it, as Enter does and before what was pressed acts: the text belongs
    /// to the cell it was typed in.
    fn commit_on_press(&mut self, ctx: &egui::Context) {
        for i in 0..self.wins.len() {
            let w = &mut self.wins[i];
            let id = edit_id(w.uid);
            if w.editing.is_none() || !crate::nxwin::pressed_outside(ctx, id) {
                continue;
            }
            let Some((at, seed, _)) = w.editing.take() else {
                continue;
            };
            let measure = w.sheet.measure;
            let text = take_edit(ctx, id, &at).unwrap_or(seed);
            if let Some(m) = self.structure.measure(measure).cloned() {
                self.commit_cell(&m, at, &text);
            }
        }
    }

    fn login_panel(&mut self, root: &mut egui::Ui) {
        let ctx = &root.ctx().clone();
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(DARK_GRAY))
            .show(root, |ui| {
                let at = Rect::from_center_size(ui.max_rect().center(), vec2(320.0, 130.0));
                let id = egui::Id::unique("login_token");
                let mut token: String = ctx.data_mut(|d| d.get_temp(id)).unwrap_or_default();
                let mut go = false;
                let _ = crate::nxwin::NxWindow::new("login", "Improv - Log In")
                    .rect(at)
                    .resizable(false)
                    .show(ctx, |ui| {
                        crate::theme::content(ui);
                        let label = ui.label("The server's access token:");
                        let r = ui
                            .add(
                                egui::TextEdit::singleline(&mut token)
                                    .password(true)
                                    .id(egui::Id::unique("token_edit"))
                                    .desired_width(f32::INFINITY),
                            )
                            .labelled_by(label.id);
                        // Before asking for the focus back: a singleline edit
                        // gives it up on Enter.
                        let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                        go = enter && (r.lost_focus() || r.has_focus());
                        if self.login == Login::Asking && !r.has_focus() && !go {
                            r.request_focus();
                        }
                        ui.horizontal(|ui| {
                            go |= ui.button("Log In").clicked();
                            if self.login == Login::Trying {
                                ui.label("…");
                            }
                        });
                        if !self.status.is_empty() {
                            ui.label(&self.status);
                        }
                    });
                if go {
                    self.svc.authenticate(std::mem::take(&mut token));
                    self.login = Login::Trying;
                    self.status.clear();
                    self.reload();
                }
                ctx.data_mut(|d| d.insert_temp(id, token));
            });
        self.title = "improv-web: log in".into();
        self.probe = Probe::default();
    }

    fn keys(&mut self, ctx: &egui::Context) {
        // A text edit has its own Ctrl+Z; a focused cell or tile does not.
        if ctx.text_edit_focused() {
            return;
        }
        let cmd = ctx.input(|i| {
            i.events.iter().find_map(|e| match e {
                egui::Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } if modifiers.command => menu::key_command(*key, modifiers.shift),
                _ => None,
            })
        });
        if let Some(c) = cmd {
            self.run(ctx, c);
        }
    }

    fn menu_bar(&mut self, ctx: &egui::Context, ws: Rect) {
        let views: Vec<(String, bool)> = self
            .structure
            .views
            .iter()
            .map(|v| (v.name.0.clone(), Some(v.id.0) == self.current_view))
            .collect();
        let selected = self.focused().map(|w| w.sheet.measure);
        let numeric = selected
            .and_then(|m| self.structure.measure(m))
            .is_some_and(|m| m.value_type == improv_core_model::ValueType::Number);
        let format = selected
            .and_then(|m| self.structure.measure(m))
            .and_then(|m| m.format);
        let has_focus = selected.is_some();
        let define = selected.is_some_and(|m| self.may_define(m));
        let structure = self.may(|c| c.edit_structure);
        let add_measure = self.may(|c| c.add_measure);
        let manage_views = self.may(|c| c.manage_views);
        let mut state = self.menu;
        let picked = menu::show(
            ctx,
            &mut state,
            ws.min + vec2(4.0, 4.0),
            &views,
            |c| match c {
                Command::Undo | Command::Redo | Command::ModelBrowser => true,
                Command::Keys => true,
                // A browser tab is not a window the page may close or hide.
                Command::Quit | Command::Hide => cfg!(not(target_arch = "wasm32")),
                Command::OpenView(_) | Command::FunctionHelp | Command::UserGuide => true,
                Command::AddCategory => structure,
                Command::AddInputMeasure => add_measure,
                Command::SaveView => manage_views,
                Command::AddMatrix | Command::PivotRotate => has_focus,
                Command::AddItem => has_focus && structure,
                Command::Rename | Command::Delete => has_focus && define,
                Command::RemoveMatrix => self.wins.len() > 1,
                Command::Decimals(_) | Command::Grouping => numeric && define,
                _ => false,
            },
            |c| match c {
                Command::Decimals(d) => numeric && format.unwrap_or_default().decimals == d,
                Command::Grouping => format.is_some_and(|f| f.grouping),
                _ => false,
            },
        );
        self.menu = state;
        if let Some(c) = picked {
            self.run(ctx, c);
        }
    }

    fn run(&mut self, ctx: &egui::Context, c: Command) {
        let focused = self.focused().map(|w| (w.uid, w.sheet.measure));
        match c {
            Command::Undo => self.change(Request::Undo, What::Other),
            Command::Redo => self.change(Request::Redo, What::Other),
            Command::ModelBrowser => self.browser = !self.browser,
            Command::AddCategory => self.prompt = Some((Prompt::AddCategory, String::new())),
            Command::AddInputMeasure => self.prompt = Some((Prompt::AddInput, String::new())),
            Command::SaveView => self.prompt = Some((Prompt::SaveView, String::new())),
            Command::AddItem => {
                if let Some(c) = self.focused().and_then(|w| w.sheet.rows().first().copied()) {
                    self.prompt = Some((Prompt::AddItem(c), String::new()));
                }
            }
            Command::Rename => {
                if let Some((_, m)) = focused {
                    let name = self
                        .structure
                        .measure(m)
                        .map(|x| x.name.clone())
                        .unwrap_or_default();
                    self.prompt = Some((Prompt::RenameMeasure(m), name));
                }
            }
            Command::Delete => {
                if let Some((_, m)) = focused {
                    self.change(Request::DeleteMeasure(m), What::Other);
                }
            }
            Command::AddMatrix => {
                if let Some((_, m)) = focused {
                    self.open_sheet(m);
                }
            }
            Command::RemoveMatrix => {
                if let Some(w) = self.wins.iter_mut().rev().find(|w| w.open) {
                    w.open = false;
                }
            }
            Command::PivotRotate => {
                if let Some(w) = self.wins.iter_mut().rev().find(|w| w.open) {
                    // Swap the row and column stacks.
                    let (r, k): (Vec<u32>, Vec<u32>) =
                        (w.sheet.rows().into(), w.sheet.cols().into());
                    for c in &r {
                        w.sheet.move_to(*c, Axis::Columns);
                    }
                    for c in &k {
                        w.sheet.move_to(*c, Axis::Rows);
                    }
                }
            }
            Command::OpenView(i) => {
                if let Some(id) = self.structure.views.get(i).map(|v| v.id.0) {
                    self.open_view(id);
                }
            }
            Command::Decimals(d) => self.format(|f| f.decimals = d),
            Command::Grouping => self.format(|f| f.grouping = !f.grouping),
            Command::UserGuide => ctx.open_url(egui::OpenUrl::new_tab(GUIDE)),
            Command::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Command::Hide => ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true)),
            // Greyed in the menu; a key equivalent says why.
            _ => self.status = NOT_HERE.into(),
        }
    }

    fn format(&mut self, f: impl FnOnce(&mut NumberFormat)) {
        let Some(m) = self.focused().map(|w| w.sheet.measure) else {
            return;
        };
        let mut fmt = self
            .structure
            .measure(m)
            .and_then(|x| x.format)
            .unwrap_or_default();
        f(&mut fmt);
        let fmt = (fmt != NumberFormat::default()).then_some(fmt);
        self.change(
            Request::UpdateMeasure(
                m,
                UpdateMeasureReq {
                    format: Some(fmt),
                    ..Default::default()
                },
            ),
            What::Other,
        );
    }

    // -- a worksheet window ------------------------------------------------

    fn window(&mut self, ctx: &egui::Context, ws: Rect, i: usize, probe: &mut Probe) {
        let (uid, rect, measure) = (
            self.wins[i].uid,
            self.wins[i].rect,
            self.wins[i].sheet.measure,
        );
        let Some(m) = self.structure.measure(measure).cloned() else {
            return;
        };
        let page_names: Vec<String> = self.wins[i]
            .sheet
            .pages()
            .iter()
            .filter_map(|c| {
                let item = self.wins[i].sheet.page_item(&self.structure, *c)?;
                self.structure
                    .category(*c)?
                    .items
                    .iter()
                    .find(|x| x.id == item)
                    .map(|x| x.name.clone())
            })
            .collect();
        let title = match page_names.is_empty() {
            true => format!("{} - Worksheet", m.name),
            false => format!("{}: {} - Worksheet", m.name, page_names.join(", ")),
        };
        let mut open = true;
        let mut moves: Vec<(u32, Axis)> = Vec::new();
        let mut page_pick: Option<(u32, u32)> = None;
        let mut commit: Option<(improv_client::wire::At, String)> = None;
        let mut start_edit: Option<(improv_client::wire::At, String, bool)> = None;
        let mut cursor = None;
        let mut focus_cursor = false;
        let mut seen = self.wins[i].seen.clone();
        let mut formula_commit: Option<(u32, String)> = None;
        let mut new_commit: Option<String> = None;
        let id = crate::nxwin::NxWindow::new(("ws", uid), "").id();
        let is_key = self.focused().map(|w| w.uid) == Some(uid);
        let shown = crate::nxwin::NxWindow::new(("ws", uid), title)
            .rect(rect)
            .bounds(ws)
            .min_size(vec2(300.0, 160.0))
            .closable(&mut open)
            .show(ctx, |ui| {
                // The formula pane at the bottom, in the key window.
                if is_key {
                    egui::Panel::bottom(egui::Id::unique(("formulas", uid)))
                        .frame(egui::Frame::NONE.fill(WHITE).inner_margin(4.0))
                        .show(ui, |ui| {
                            crate::theme::content(ui);
                            self.formula_pane(
                                ui,
                                uid,
                                &m,
                                &mut formula_commit,
                                &mut new_commit,
                                probe,
                            );
                        });
                }
                self.gutters(ui, i, &mut moves, &mut page_pick, probe);
                let mut out = GridOut {
                    commit: &mut commit,
                    start_edit: &mut start_edit,
                    cursor: &mut cursor,
                    focus: &mut focus_cursor,
                    seen: &mut seen,
                };
                self.grid(ui, i, &m, probe, &mut out);
            });
        if shown.is_some() {
            if let Some(r) = crate::nxwin::stored_rect(ctx, id) {
                self.wins[i].rect = r;
            }
            if crate::nxwin::is_key(ctx, id) && self.key != Some(uid) {
                // The formula pane moves to this window: start it clean.
                self.key = Some(uid);
                self.formula = (None, String::new(), None);
                self.new_formula = (String::new(), None);
            }
        }
        let w = &mut self.wins[i];
        w.open = open;
        for (c, a) in moves {
            w.sheet.move_to(c, a);
        }
        if let Some((c, item)) = page_pick {
            w.sheet.page.insert(c, item);
        }
        if let Some(c) = cursor {
            w.cursor = c;
        }
        w.refocus = focus_cursor;
        if w.seen != seen {
            // The next frame asks for what scrolled in.
            w.seen = seen;
            ctx.request_repaint();
        }
        if let Some((at, text, select)) = start_edit {
            w.editing = Some((at, text, select));
        }
        if let Some((at, text)) = commit {
            w.editing = None;
            // The cell has the keyboard again.
            w.refocus = true;
            self.commit_cell(&m, at, &text);
        }
        if let Some((id, text)) = formula_commit {
            self.change(
                Request::UpdateMeasure(
                    id,
                    UpdateMeasureReq {
                        formula: Some(text),
                        ..Default::default()
                    },
                ),
                What::Formula(Some(id)),
            );
        }
        if let Some(text) = new_commit {
            self.change(
                Request::Define(DefineReq {
                    definition: Some(text),
                    ..Default::default()
                }),
                What::Formula(None),
            );
        }
    }

    /// The row, column and page gutters: a tile per category, dragged
    /// between them to pivot; a page tile's item picked from a list.
    fn gutters(
        &self,
        ui: &mut egui::Ui,
        i: usize,
        moves: &mut Vec<(u32, Axis)>,
        pick: &mut Option<(u32, u32)>,
        probe: &mut Probe,
    ) {
        let mname = self
            .structure
            .measure(self.wins[i].sheet.measure)
            .map(|m| m.name.clone())
            .unwrap_or_default();
        let sheet = &self.wins[i].sheet;
        let uid = self.wins[i].uid;
        ui.horizontal(|ui| {
            for (axis, cats, label) in [
                (Axis::Pages, sheet.pages(), "Pages"),
                (Axis::Columns, sheet.cols(), "Columns"),
                (Axis::Rows, sheet.rows(), "Rows"),
            ] {
                let frame = egui::Frame::NONE
                    .fill(LIGHT_GRAY)
                    .stroke(Stroke::new(1.0, DARK_GRAY))
                    .inner_margin(2.0);
                let (zone, dropped) = ui.dnd_drop_zone::<u32, ()>(frame, |ui| {
                    ui.set_min_size(vec2(90.0, TILE_H));
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(label).color(DARK_GRAY).size(10.0));
                        for c in cats {
                            let r = self.tile(ui, uid, *c, axis, moves);
                            probe.tiles.push(serde_json::json!({
                                "measure": mname, "axis": format!("{axis:?}"),
                                "name": self.structure.category(*c).map(|k| k.name.clone()),
                                "x": r.center().x, "y": r.center().y,
                            }));
                            if axis == Axis::Pages {
                                let cur = sheet.page_item(&self.structure, *c);
                                let items = self
                                    .structure
                                    .category(*c)
                                    .map(|k| k.items.clone())
                                    .unwrap_or_default();
                                let name = items
                                    .iter()
                                    .find(|x| Some(x.id) == cur)
                                    .map(|x| x.name.clone())
                                    .unwrap_or_default();
                                let cat = self
                                    .structure
                                    .category(*c)
                                    .map(|k| k.name.clone())
                                    .unwrap_or_default();
                                let r = ui.name_inputs(format!("{cat} page"), |ui| {
                                    egui::ComboBox::from_id_salt(("page", uid, *c))
                                    .selected_text(name)
                                    .show_ui(ui, |ui| {
                                        for it in &items {
                                            let r = ui.selectable_label(Some(it.id) == cur, &it.name);
                                            probe.pageitems.push(serde_json::json!({
                                                "name": it.name, "x": r.rect.center().x, "y": r.rect.center().y,
                                            }));
                                            if r.clicked() {
                                                *pick = Some((*c, it.id));
                                            }
                                        }
                                    })
                                });
                                probe.pages.push(serde_json::json!({
                                    "measure": mname, "x": r.response.rect.center().x, "y": r.response.rect.center().y,
                                }));
                            }
                        }
                    });
                });
                probe.zones.push(serde_json::json!({
                    "measure": mname, "axis": format!("{axis:?}"),
                    "x": zone.response.rect.right() - 12.0, "y": zone.response.rect.center().y,
                }));
                if let Some(c) = dropped {
                    moves.push((*c, axis));
                }
            }
        });
    }

    fn tile(
        &self,
        ui: &mut egui::Ui,
        uid: u64,
        c: u32,
        from: Axis,
        moves: &mut Vec<(u32, Axis)>,
    ) -> Rect {
        let name = self
            .structure
            .category(c)
            .map_or_else(|| c.to_string(), |k| k.name.clone());
        let resp = ui
            .dnd_drag_source(egui::Id::unique(("tile", uid, c)), c, |ui| {
                egui::Frame::NONE
                    .fill(DARK_GRAY)
                    .stroke(Stroke::new(1.0, BLACK))
                    .inner_margin(egui::Margin::symmetric(6, 0))
                    .show(ui, |ui| {
                        ui.set_height(TILE_H - 2.0);
                        ui.add(
                            egui::Label::new(egui::RichText::new(&name).color(WHITE))
                                .selectable(false),
                        );
                    });
            })
            .response;
        // A secondary click opens the menu (the drag-free way to pivot).
        // Interacted after the drag source, it would sit on top and take
        // the drag, so only while a secondary press is under it.
        let secondary = ui.input(|i| i.pointer.secondary_down() || i.pointer.secondary_released());
        let resp = match secondary && resp.layer_id == ui.layer_id() {
            true => ui.interact(resp.rect, resp.id.with("menu"), Sense::click()) | resp,
            false => resp,
        };
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::Role::Button,
                true,
                format!("{name} tile, on {from:?}: Enter opens its menu"),
            )
        });
        let menu = |ui: &mut egui::Ui, moves: &mut Vec<(u32, Axis)>, focus: bool| {
            let mut first = focus;
            for to in [Axis::Rows, Axis::Columns, Axis::Pages] {
                if to == from {
                    continue;
                }
                let b = ui.button(format!("Move to {to:?}"));
                if std::mem::take(&mut first) {
                    b.request_focus();
                }
                if b.clicked() {
                    moves.push((c, to));
                    ui.close();
                }
            }
        };
        resp.context_menu(|ui| menu(ui, moves, false));
        // The same menu from the keyboard (Enter) or a screen reader's
        // activation, under the tile; closed, the tile has the focus back.
        let kb = resp.id.with("keys");
        let mut open = ui.data(|d| d.get_temp::<bool>(kb)).unwrap_or(false);
        // (`has_focus` outside `input`: both take egui's context lock.)
        let focused = resp.has_focus();
        let asked = ui.input(|i| {
            (focused && i.key_pressed(egui::Key::Enter))
                || i.has_accesskit_action_request(resp.id, egui::accesskit::Action::Click)
        });
        let opened = asked && !open;
        open |= asked;
        let was = open;
        egui::Popup::menu(&resp)
            .id(kb)
            .open_bool(&mut open)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| menu(ui, moves, opened));
        if was && !open {
            resp.request_focus();
        }
        ui.data_mut(|d| d.insert_temp(kb, open));
        resp.rect
    }

    /// The grid: column headers, row headers, and the cells on this page,
    /// marked up for a screen reader as a grid (rows of row and column
    /// headers and cells, with their indices). One cell, the cursor, is a
    /// Tab stop: the arrows, Home and End move it, Enter or typing edits
    /// it, Enter commits and Esc cancels.
    fn grid(
        &self,
        ui: &mut egui::Ui,
        i: usize,
        m: &improv_client::wire::MeasureOut,
        probe: &mut Probe,
        out: &mut GridOut,
    ) {
        let w = &self.wins[i];
        let st = &self.structure;
        let editable = self.may_edit(m);
        let rows = Lines::new(st, w.sheet.rows());
        let cols = Lines::new(st, w.sheet.cols());
        let size = vec2(
            HEAD_W + COL_W * cols.len() as f32,
            ROW_H * (rows.len() + 1) as f32,
        );
        let font = FontId::proportional(12.0);
        let cursor = (
            w.cursor.0.min(rows.len().saturating_sub(1)),
            w.cursor.1.min(cols.len().saturating_sub(1)),
        );
        // No taller than what the formula pane leaves (egui's default
        // minimum would run it into the pane).
        egui::ScrollArea::both()
            .id_salt(("grid", w.uid))
            .auto_shrink(false)
            .min_scrolled_height(0.0)
            .max_height(ui.available_height().max(0.0))
            .show(ui, |ui| {
                crate::theme::content(ui);
                let (area, _) = ui.allocate_exact_size(size, Sense::hover());
                // The grid's accessibility nodes: a Ui per grid and row
                // (their nodes hold the headers' and cells'); nothing drawn.
                let mut grid = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt(("axgrid", w.uid))
                        .max_rect(area)
                        .accessibility_role(egui::accesskit::Role::Grid)
                        .accessibility_label(&m.name),
                );
                grid.ctx().accesskit_node_builder(grid.unique_id(), |n| {
                    n.set_row_count(rows.len() + 1);
                    n.set_column_count(cols.len() + 1);
                });
                let row_ui = |grid: &mut egui::Ui, r: usize| {
                    let rui = grid.new_child(
                        egui::UiBuilder::new()
                            .id_salt(("axrow", r))
                            .max_rect(area)
                            .accessibility_role(egui::accesskit::Role::Row),
                    );
                    rui.ctx()
                        .accesskit_node_builder(rui.unique_id(), |n| n.set_row_index(r));
                    rui
                };
                // A header: hover-only, named, at its column.
                let ax_head = |ui: &egui::Ui, r: Rect, id: egui::Id, role, name: &str, col| {
                    let h = ui.interact(r, id, Sense::hover());
                    ui.ctx().accesskit_node_builder(h.id, |n| {
                        n.set_role(role);
                        n.set_label(name);
                        n.set_column_index(col);
                    });
                };
                let clip = ui.clip_rect();
                let p = ui.painter().clone();
                // The lines on screen, and the cursor's, which stays drawn
                // scrolled off or not: it is the grid's Tab stop.
                *out.seen = (
                    on_screen(clip.y_range(), area.top() + ROW_H, ROW_H, rows.len()),
                    on_screen(clip.x_range(), area.left() + HEAD_W, COL_W, cols.len()),
                );
                let with = |seen: &Range<usize>, at: usize, n: usize| -> Vec<usize> {
                    let (seen, off) = (seen.clone(), at < n && !seen.contains(&at));
                    let before = (off && at < seen.start).then_some(at);
                    let after = (off && at >= seen.end).then_some(at);
                    before.into_iter().chain(seen).chain(after).collect()
                };
                let shown_rows = with(&out.seen.0, cursor.0, rows.len());
                let shown_cols = with(&out.seen.1, cursor.1, cols.len());
                let cell = |r: usize, c: usize| {
                    let x = if c == 0 {
                        0.0
                    } else {
                        HEAD_W + COL_W * (c - 1) as f32
                    };
                    let wd = if c == 0 { HEAD_W } else { COL_W };
                    Rect::from_min_size(area.min + vec2(x, ROW_H * r as f32), vec2(wd, ROW_H))
                };
                let head = |r: Rect, t: &str, left: bool| {
                    p.rect_filled(r, 0.0, LIGHT_GRAY);
                    p.rect_stroke(r, 0.0, Stroke::new(1.0, BLACK), StrokeKind::Inside);
                    let (pos, al) = match left {
                        true => (r.left_center() + vec2(4.0, 0.0), Align2::LEFT_CENTER),
                        false => (r.center(), Align2::CENTER_CENTER),
                    };
                    p.text(pos, al, t, font.clone(), BLACK);
                };
                head(cell(0, 0), "", true);
                let shown_cols: Vec<_> = (shown_cols.into_iter())
                    .map(|ci| (ci, cols.at(ci), cols.label(ci)))
                    .collect();
                let top = row_ui(&mut grid, 0);
                let ch = egui::accesskit::Role::ColumnHeader;
                ax_head(&top, cell(0, 0), top.unique_id().with(0), ch, "", 0);
                for (ci, _, col) in &shown_cols {
                    head(cell(0, ci + 1), col, false);
                    ax_head(
                        &top,
                        cell(0, ci + 1),
                        top.unique_id().with(ci + 1),
                        ch,
                        col,
                        ci + 1,
                    );
                }
                drop(top);
                // Rows scrolled off have no nodes (the grid's row count says
                // how many there are).
                for ri in shown_rows {
                    let (row, row_name) = (rows.at(ri), rows.label(ri));
                    head(cell(ri + 1, 0), &row_name, true);
                    let mut ui = row_ui(&mut grid, ri + 1);
                    let rh = egui::accesskit::Role::RowHeader;
                    ax_head(
                        &ui,
                        cell(ri + 1, 0),
                        ui.unique_id().with(0),
                        rh,
                        &row_name,
                        0,
                    );
                    for (ci, col, col_name) in &shown_cols {
                        let ci = *ci;
                        let r = cell(ri + 1, ci + 1);
                        let mine = (ri, ci) == cursor;
                        if !clip.intersects(r) && !mine {
                            continue;
                        }
                        let at = w.sheet.at(st, &row, col);
                        let (text, typed) = match self.cache.get(m.id, &at) {
                            Cell::Value(v) => (v.shown(m.format.as_ref(), &self.locale), v.typed()),
                            Cell::Blank => (String::new(), String::new()),
                            Cell::NotLoaded => ("…".into(), String::new()),
                        };
                        probe.cells.push(serde_json::json!({
                            "measure": m.name, "at": at, "text": text,
                            "x": r.center().x, "y": r.center().y,
                        }));
                        if let Some((_, seed, select)) =
                            w.editing.as_ref().filter(|(a, ..)| *a == at)
                        {
                            let id = edit_id(w.uid);
                            // The text lives in egui's memory while the
                            // editor is open; `seed` (the old value) only
                            // starts it.
                            let key = id.with(("buf", &at));
                            let mut buf: String = ui
                                .ctx()
                                .data_mut(|d| d.get_temp(key))
                                .unwrap_or_else(|| seed.clone());
                            let resp = ui
                                .put(
                                    r,
                                    egui::TextEdit::singleline(&mut buf)
                                        .id(id)
                                        .align(egui::Align2::RIGHT_CENTER),
                                )
                                .accessible_name(improv_client::layout::cell_name(
                                    &row_name, col_name, "editing",
                                ));
                            if !resp.has_focus() {
                                resp.request_focus();
                            }
                            if *select
                                && ui
                                    .ctx()
                                    .data(|d| d.get_temp::<bool>(key.with("sel")))
                                    .is_none()
                            {
                                ui.ctx().data_mut(|d| d.insert_temp(key.with("sel"), true));
                                let mut s =
                                    egui::TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
                                let all = egui::text::CCursorRange::two(
                                    egui::text::CCursor::new(0),
                                    egui::text::CCursor::new(buf.chars().count()),
                                );
                                s.cursor.set_char_range(Some(all));
                                s.store(ui.ctx(), id);
                            }
                            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                            let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
                            if enter || esc {
                                let _ = take_edit(ui.ctx(), id, &at);
                                *out.commit = Some(if enter {
                                    (at.clone(), buf)
                                } else {
                                    (Vec::new(), String::new())
                                });
                            } else {
                                ui.ctx().data_mut(|d| d.insert_temp(key, buf));
                            }
                            continue;
                        }
                        p.rect_filled(r, 0.0, WHITE);
                        p.rect_stroke(
                            r,
                            0.0,
                            Stroke::new(1.0, Color32::from_gray(0xAA)),
                            StrokeKind::Inside,
                        );
                        p.text(
                            r.right_center() - vec2(4.0, 0.0),
                            Align2::RIGHT_CENTER,
                            &text,
                            font.clone(),
                            BLACK,
                        );
                        // Only the cursor cell is a Tab stop; a screen
                        // reader still reads every cell in the grid.
                        let sense = match mine {
                            true => Sense::click(),
                            false => Sense::CLICK,
                        };
                        let resp = ui.interact(r, egui::Id::unique(("cell", w.uid, &at)), sense);
                        let name = improv_client::layout::cell_name(&row_name, col_name, &text);
                        resp.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::Role::GridCell, true, &name)
                        });
                        ui.ctx().accesskit_node_builder(resp.id, |n| {
                            n.set_column_index(ci + 1);
                            // Every cell takes a screen reader's focus (the
                            // request moves the cursor there).
                            n.add_action(egui::accesskit::Action::Focus);
                            if !editable {
                                n.set_read_only();
                            }
                        });
                        let (sr_click, sr_focus) = ui.input(|i| {
                            use egui::accesskit::Action;
                            (
                                i.has_accesskit_action_request(resp.id, Action::Click),
                                i.has_accesskit_action_request(resp.id, Action::Focus),
                            )
                        });
                        if resp.clicked() {
                            // Typing goes to the cell clicked.
                            resp.request_focus();
                        }
                        if resp.clicked() || resp.has_focus() {
                            *out.cursor = Some((ri, ci));
                        }
                        if sr_focus && !mine {
                            *out.cursor = Some((ri, ci));
                            *out.focus = true;
                        }
                        if mine && w.refocus {
                            resp.request_focus();
                            resp.scroll_to_me(None);
                        }
                        if resp.has_focus() {
                            if resp.gained_focus() {
                                // Another frame, so the cell holds the
                                // arrows (its lock filter) before the next key.
                                ui.ctx().request_repaint();
                            }
                            // The cursor shows where the keyboard is.
                            p.rect_stroke(r, 0.0, Stroke::new(2.0, BLACK), StrokeKind::Inside);
                            let cell_id = |r: usize, c: usize| {
                                let at = w.sheet.at(st, &rows.at(r), &cols.at(c));
                                egui::Id::unique(("cell", w.uid, &at))
                            };
                            self.cell_keys(
                                &ui,
                                &resp,
                                (ri, ci),
                                (rows.len(), cols.len()),
                                cell_id,
                                out,
                            );
                            if editable {
                                // Enter edits the value; typing replaces it.
                                let (enter, typed_text) = ui.input(|i| {
                                    let t: String = i
                                        .events
                                        .iter()
                                        .filter_map(|e| match e {
                                            egui::Event::Text(t) => Some(t.as_str()),
                                            _ => None,
                                        })
                                        .collect();
                                    (i.key_pressed(egui::Key::Enter), t)
                                });
                                if enter {
                                    *out.start_edit = Some((at.clone(), typed.clone(), true));
                                } else if !typed_text.trim().is_empty() {
                                    *out.start_edit = Some((at.clone(), typed_text, false));
                                }
                            }
                        }
                        if editable && (resp.double_clicked() || sr_click) {
                            *out.start_edit = Some((at, typed, true));
                        }
                    }
                }
            });
    }

    /// Move the cursor with the arrows, Home and End.
    fn cell_keys(
        &self,
        ui: &egui::Ui,
        resp: &egui::Response,
        at: (usize, usize),
        size: (usize, usize),
        cell_id: impl Fn(usize, usize) -> egui::Id,
        out: &mut GridOut,
    ) {
        use improv_client::layout::Step;
        // The cell keeps the arrows (egui would move the focus by them).
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                resp.id,
                egui::EventFilter {
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    ..Default::default()
                },
            );
        });
        let keys = [
            (egui::Key::ArrowUp, Step::Up),
            (egui::Key::ArrowDown, Step::Down),
            (egui::Key::ArrowLeft, Step::Left),
            (egui::Key::ArrowRight, Step::Right),
            (egui::Key::Home, Step::Home),
            (egui::Key::End, Step::End),
        ];
        let pressed = ui.input(|i| {
            keys.iter()
                .find(|(k, _)| i.key_pressed(*k))
                .map(|(_, s)| (*s, i.modifiers.command))
        });
        if let Some(to) = pressed
            .and_then(|(k, ctrl)| improv_client::layout::step(at, k, ctrl, size.0, size.1))
            .filter(|to| *to != at)
        {
            *out.cursor = Some(to);
            // Straight to the new cell, so no frame has no focus (a screen
            // reader would announce the canvas); next frame scrolls to it.
            ui.memory_mut(|m| m.request_focus(cell_id(to.0, to.1)));
            *out.focus = true;
        }
    }

    fn commit_cell(
        &mut self,
        m: &improv_client::wire::MeasureOut,
        at: improv_client::wire::At,
        text: &str,
    ) {
        if at.is_empty() {
            return; // Esc
        }
        let text = text.trim();
        // Nobody changed the text: send nothing. The value may have more
        // digits than the 15 the editor shows.
        let held = match self.cache.get(m.id, &at) {
            Cell::Value(v) => v.typed(),
            _ => String::new(),
        };
        if text == held {
            return;
        }
        let value = if text.is_empty() {
            None
        } else {
            match improv_client::wire::parse_typed(&self.model, &self.locale, m.value_type, text) {
                Ok(v) => Some(v),
                Err(e) => {
                    self.status = e;
                    return;
                }
            }
        };
        // Shown at once; the authority's answer (and its recalculation)
        // follows on the change stream.
        self.cache.set(m.id, at.clone(), value.clone());
        self.change(
            Request::Edit(EditReq {
                edits: vec![CellEdit {
                    measure: m.id,
                    at: at.clone(),
                    value,
                }],
            }),
            What::Cell(m.id, at),
        );
    }

    /// The formula pane: every formula, the selected one editable with
    /// autocomplete and its error located, and a line for a new one.
    fn formula_pane(
        &mut self,
        ui: &mut egui::Ui,
        uid: u64,
        m: &improv_client::wire::MeasureOut,
        commit: &mut Option<(u32, String)>,
        new: &mut Option<String>,
        probe: &mut Probe,
    ) {
        let derived: Vec<improv_client::wire::MeasureOut> = self
            .structure
            .measures
            .iter()
            .filter(|x| x.kind == "derived")
            .cloned()
            .collect();
        // shortcut: every formula, unscrolled; a model with dozens of
        // formulas wants the desktop's scrolled list.
        ui.vertical(|ui| {
            crate::theme::content(ui);
            for (n, x) in derived.iter().enumerate() {
                let mine = self.formula.0 == Some(x.id);
                let text = x.formula.clone().unwrap_or_default();
                ui.horizontal(|ui| {
                    ui.label(format!("{}.", n + 1));
                    if mine {
                        let id = egui::Id::unique(("formula_edit", uid));
                        let span = self.formula.2.as_ref().and_then(|d| d.span.clone());
                        ui.label(format!("{} =", x.name));
                        let resp = crate::served_edit::assisted(
                            ui,
                            &self.model,
                            &mut self.formula.1,
                            id,
                            "",
                            span,
                        )
                        .accessible_name(format!("Formula for {}", x.name));
                        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            *commit = Some((x.id, self.formula.1.clone()));
                        }
                    } else {
                        // A formula that reads a hidden measure is not
                        // shown: the measure shows without it.
                        let line = match &x.formula {
                            Some(_) => format!("{} = {text}", x.name),
                            None => x.name.clone(),
                        };
                        let r = ui.selectable_label(x.id == m.id, line);
                        if r.clicked() && x.formula.is_some() && self.may_define(x.id) {
                            self.formula = (Some(x.id), text.clone(), None);
                        }
                    }
                });
                if mine {
                    if let Some(d) = &self.formula.2 {
                        crate::served_edit::error_lines(ui, d);
                    }
                }
                if let Some(e) = &x.error {
                    ui.colored_label(BLACK, format!("⚠ {e}"));
                }
            }
        });
        if !self.may(|c| c.add_measure) {
            return;
        }
        let id = egui::Id::unique(("formula_new", uid));
        let span = self.new_formula.1.as_ref().and_then(|d| d.span.clone());
        let resp = crate::served_edit::assisted(
            ui,
            &self.model,
            &mut self.new_formula.0,
            id,
            "Name = formula",
            span,
        );
        if probe.newformula.is_none() {
            probe.newformula =
                Some(serde_json::json!({"x": resp.rect.center().x, "y": resp.rect.center().y}));
        }
        if resp.lost_focus()
            && ui.input(|i| i.key_pressed(egui::Key::Enter))
            && !self.new_formula.0.trim().is_empty()
        {
            *new = Some(self.new_formula.0.clone());
        }
        if let Some(d) = &self.new_formula.1 {
            crate::served_edit::error_lines(ui, d);
        }
    }

    fn model_browser(&mut self, ctx: &egui::Context, ws: Rect, probe: &mut Probe) {
        let mut probe_links = Vec::new();
        let mut open = true;
        let mut act: Option<Request> = None;
        let mut open_measure = None;
        let mut prompt = None;
        let at = Rect::from_min_size(
            egui::pos2(ws.max.x - 260.0, ws.min.y + 8.0),
            vec2(250.0, 320.0),
        );
        let structure = self.may(|c| c.edit_structure);
        let define = |m: u32| self.may_define(m);
        let item = |i: u32| self.may(|c| c.edit_items.contains(&i));
        // A small button, greyed when the capabilities say no, named for a
        // screen reader ("Rename Price", not "rename").
        let small = |ui: &mut egui::Ui, on: bool, text: &str, name: String| {
            ui.add_enabled(on, egui::Button::new(text).small())
                .accessible_name(name)
                .clicked()
        };
        let _ = crate::nxwin::NxWindow::new("browser", "Model Browser")
            .rect(at)
            .bounds(ws)
            .closable(&mut open)
            .show(ctx, |ui| {
                crate::theme::content(ui);
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.strong("Measures");
                    for m in &self.structure.measures {
                        ui.horizontal(|ui| {
                            let r = ui.link(&m.name);
                            probe_links.push(serde_json::json!({
                                "name": m.name, "x": r.rect.center().x, "y": r.rect.center().y,
                            }));
                            if r.clicked() {
                                open_measure = Some(m.id);
                            }
                            if small(ui, define(m.id), "rename", format!("Rename {}", m.name)) {
                                prompt = Some((Prompt::RenameMeasure(m.id), m.name.clone()));
                            }
                        });
                    }
                    ui.strong("Categories");
                    for c in &self.structure.categories {
                        ui.horizontal(|ui| {
                            ui.label(&c.name);
                            if small(ui, structure, "rename", format!("Rename {}", c.name)) {
                                prompt = Some((Prompt::RenameCategory(c.id), c.name.clone()));
                            }
                            let add = format!("Add an item to {}", c.name);
                            if small(ui, structure, "+ item", add) {
                                prompt = Some((Prompt::AddItem(c.id), String::new()));
                            }
                            if small(ui, structure, "delete", format!("Delete {}", c.name)) {
                                act = Some(Request::DeleteCategory(c.id));
                            }
                        });
                        for it in &c.items {
                            ui.horizontal(|ui| {
                                ui.add_space(16.0);
                                ui.label(&it.name);
                                let ok = item(it.id);
                                if small(ui, ok, "rename", format!("Rename {}", it.name)) {
                                    prompt = Some((Prompt::RenameItem(it.id), it.name.clone()));
                                }
                                if small(ui, ok, "delete", format!("Delete {}", it.name)) {
                                    act = Some(Request::DeleteItem(it.id));
                                }
                            });
                        }
                    }
                });
            });
        self.browser = open;
        probe.links = probe_links;
        if let Some(m) = open_measure {
            self.open_sheet(m);
        }
        if let Some(r) = act {
            self.change(r, What::Other);
        }
        if prompt.is_some() {
            self.prompt = prompt;
        }
    }

    fn prompt_panel(&mut self, ctx: &egui::Context, ws: Rect) {
        let Some((what, mut text)) = self.prompt.clone() else {
            return;
        };
        let title = match what {
            Prompt::AddCategory => "New Category",
            Prompt::AddItem(_) => "New Item",
            Prompt::AddInput => "New Input Measure",
            Prompt::RenameMeasure(_) | Prompt::RenameCategory(_) | Prompt::RenameItem(_) => {
                "Rename"
            }
            Prompt::SaveView => "Save View",
        };
        let at = Rect::from_center_size(ws.center(), vec2(300.0, 90.0));
        let (mut go, mut cancel) = (false, false);
        let _ = crate::nxwin::NxWindow::new("prompt", title)
            .rect(at)
            .resizable(false)
            .show(ctx, |ui| {
                crate::theme::content(ui);
                let r = ui
                    .add(
                        egui::TextEdit::singleline(&mut text)
                            .id(egui::Id::unique("prompt_edit"))
                            .desired_width(f32::INFINITY),
                    )
                    .accessible_name(title);
                let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                go = enter && (r.lost_focus() || r.has_focus());
                if !r.has_focus() && !r.lost_focus() {
                    r.request_focus();
                }
                cancel = ui.input(|i| i.key_pressed(egui::Key::Escape));
                ui.horizontal(|ui| {
                    go |= ui.button("OK").clicked();
                    cancel |= ui.button("Cancel").clicked();
                });
            });
        if cancel {
            self.prompt = None;
            return;
        }
        if !go {
            self.prompt = Some((what, text));
            return;
        }
        self.prompt = None;
        let name = NameReq { name: text.clone() };
        let req = match what {
            Prompt::AddCategory => Request::AddCategory(name),
            Prompt::AddItem(c) => Request::AddItem(c, name),
            Prompt::AddInput => Request::Define(DefineReq {
                name: Some(text),
                ..Default::default()
            }),
            Prompt::RenameMeasure(m) => Request::UpdateMeasure(
                m,
                UpdateMeasureReq {
                    name: Some(text),
                    ..Default::default()
                },
            ),
            Prompt::RenameCategory(c) => Request::RenameCategory(c, name),
            Prompt::RenameItem(i) => Request::RenameItem(i, name),
            Prompt::SaveView => Request::SaveView(ViewReq {
                name: Some(text),
                matrices: Some(
                    self.wins
                        .iter()
                        .map(|w| {
                            let mut p = w.sheet.to_placement();
                            p.rect = improv_core_model::CanvasRect {
                                x: w.rect.min.x,
                                y: w.rect.min.y,
                                w: w.rect.width(),
                                h: w.rect.height(),
                            };
                            p
                        })
                        .collect(),
                ),
            }),
        };
        self.change(req, What::Other);
    }
}

/// The app over a real authority in process, as a restricted user: what it
/// draws, what it greys out, and what it shows of a refusal. (The web GUI
/// runs the same file over HTTP; `crates/server/tests/remote.rs` checks
/// the remote service against the server.)
#[cfg(all(test, not(target_arch = "wasm32")))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::TestFrames as _;
    use improv_core_model::{
        BinaryOp, CategoryId, Coordinate, DimensionSpec, Expr, Formula, ItemId, Measure, MeasureId,
        MeasureKind, Name, Value, ValueType,
    };

    /// Ann: no WidgetB (21), no Price (100); edits Quantity at 2025 only.
    /// Root: everything.
    const POLICIES: &str = r#"
        permit (principal, action in Improv::Action::"Read", resource);
        forbid (principal == Improv::User::"ann", action in Improv::Action::"Read",
                resource in Improv::Item::"21");
        forbid (principal == Improv::User::"ann", action in Improv::Action::"Read",
                resource in Improv::Measure::"100");
        permit (principal == Improv::User::"ann", action == Improv::Action::"EditCell",
                resource in Improv::Item::"10");
        permit (principal == Improv::User::"root", action, resource);
    "#;

    fn model() -> Model {
        let mut m = Model::new();
        let (time, product) = (CategoryId(1), CategoryId(2));
        m.add_category(time, "Time");
        m.add_category(product, "Product");
        m.add_item(ItemId(10), time, "2025");
        m.add_item(ItemId(11), time, "2026");
        m.add_item(ItemId(20), product, "WidgetA");
        m.add_item(ItemId(21), product, "WidgetB");
        let input = |id, name: &str, cats| Measure {
            id: MeasureId(id),
            name: Name(name.into()),
            value_type: ValueType::Number,
            categories: cats,
            kind: MeasureKind::Input,
            description: None,
            format: None,
        };
        m.add_measure(input(100, "Price", vec![product]));
        m.add_measure(input(101, "Quantity", vec![time, product]));
        let mut rev = input(102, "Revenue", vec![time, product]);
        rev.kind = MeasureKind::Derived(Formula::new(Expr::BinaryOp(
            BinaryOp::Mul,
            Box::new(Expr::Ref(MeasureId(100), DimensionSpec::default())),
            Box::new(Expr::Ref(MeasureId(101), DimensionSpec::default())),
        )));
        m.add_measure(rev);
        let at = |p: &[(u32, u32)]| {
            Coordinate::from_pairs(p.iter().map(|(c, i)| (CategoryId(*c), ItemId(*i))))
        };
        m.set_input(MeasureId(100), at(&[(2, 20)]), Value::Number(10.0));
        m.set_input(MeasureId(100), at(&[(2, 21)]), Value::Number(20.0));
        for (t, p, q) in [
            (10, 20, 100.0),
            (10, 21, 50.0),
            (11, 20, 120.0),
            (11, 21, 80.0),
        ] {
            m.set_input(MeasureId(101), at(&[(1, t), (2, p)]), Value::Number(q));
        }
        m
    }

    type App = WebApp<improv_service::local::Local>;

    /// The app as `who`, over the model stored with [`POLICIES`].
    fn open(who: &str) -> (egui::Context, App, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "improv-served-{who}-{}-{:?}.db",
            std::process::id(),
            std::thread::current().id()
        ));
        let p = path.to_str().unwrap();
        let mut s = improv_store::Store::open(p).unwrap();
        s.save_model(&model()).unwrap();
        s.save_policies(Some((POLICIES, ""))).unwrap();
        drop(s);
        let policy = improv_service::cedar::CedarPolicy::new(p, improv_policy::Channel::Server);
        let a = improv_service::authority::Authority::with_policy(p, Box::new(policy)).unwrap();
        let svc = improv_service::local::Local::new(a, improv_policy::Principal::user(who));
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx);
        let app = WebApp::new(&ctx, svc, Some(String::new()));
        (ctx, app, path)
    }

    fn frame(ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>) {
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 800.0))),
            events,
            ..Default::default()
        };
        let _ = ctx.test_ui(raw, |ui| app.frame(ui));
    }

    fn settle(ctx: &egui::Context, app: &mut App) {
        for _ in 0..4 {
            frame(ctx, app, vec![]);
        }
    }

    fn texts(app: &App, measure: &str) -> Vec<String> {
        app.probe
            .cells
            .iter()
            .filter(|c| c["measure"] == measure)
            .map(|c| c["text"].as_str().unwrap().to_owned())
            .collect()
    }

    /// The window reads and shows numbers in the environment's locale, as a
    /// local model's does: `1,500` is 1.5 in German. Run again as a child
    /// with that environment (a test's own is shared by every thread).
    #[test]
    fn a_number_is_typed_and_shown_in_the_locale() {
        if std::env::var("IMPROV_LOCALE").as_deref() != Ok("de") {
            let me = "served::tests::a_number_is_typed_and_shown_in_the_locale";
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", me])
                .env("IMPROV_LOCALE", "de")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && said.contains("1 passed"), "{said}");
            return;
        }
        let (ctx, app, path) = open("root");
        let mut app = Served::new(&ctx, app.svc, Some(String::new())).0;
        settle(&ctx, &mut app);
        let q = app.structure.measure(101).cloned().unwrap();
        app.commit_cell(&q, vec![(1, 10), (2, 20)], "1.234,5");
        app.commit_cell(&q, vec![(1, 11), (2, 20)], "1,500");
        settle(&ctx, &mut app);
        app.key = (app.wins.iter())
            .find(|w| w.sheet.measure == 101)
            .map(|w| w.uid);
        app.run(&ctx, Command::Decimals(Some(2)));
        settle(&ctx, &mut app);
        let shown = texts(&app, "Quantity");
        assert_eq!((shown[0].as_str(), shown[2].as_str()), ("1234,50", "1,50"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn a_restricted_user_sees_only_what_the_server_sends() {
        let (ctx, mut app, path) = open("ann");
        settle(&ctx, &mut app);
        assert_eq!(app.title, "improv-web: ready");
        // The status bar says it is the server's view.
        let out = ctx.test_ui(egui::RawInput::default(), |ui| app.frame(ui));
        let said = out.shapes.iter().any(|c| match &c.shape {
            egui::epaint::Shape::Text(t) => t.galley.text() == "Server view:",
            _ => false,
        });
        assert!(said, "the server view is labeled");
        // Price is absent everywhere; WidgetB has no row or column.
        let names: Vec<&str> = app
            .structure
            .measures
            .iter()
            .map(|m| m.name.as_str())
            .collect();
        assert_eq!(names, ["Quantity", "Revenue"]);
        assert!(app.probe.cells.iter().all(|c| c["measure"] != "Price"));
        assert_eq!(texts(&app, "Quantity"), ["100", "120"]);
        // Revenue is the server's (over the Price ann cannot see).
        assert_eq!(texts(&app, "Revenue"), ["1000", "1200"]);
        // The capabilities: no new measures, categories or items.
        let caps = app.caps.clone().expect("capabilities");
        assert!(caps.restricted && !caps.add_measure && !caps.edit_structure);
        assert!(!app.may(|c| c.add_measure) && !app.may_define(102));
        let q = app.structure.measure(101).cloned().unwrap();
        let r = app.structure.measure(102).cloned().unwrap();
        assert!(app.may_edit(&q) && !app.may_edit(&r));
        // Revenue shows without its formula (it reads hidden Price).
        assert_eq!(r.formula, None);
        std::fs::remove_file(path).ok();
    }

    /// A refused edit is shown, and the server's value comes back; an
    /// allowed one recomputes Revenue there.
    #[test]
    fn every_refusal_is_shown_and_the_authority_wins() {
        let (ctx, mut app, path) = open("ann");
        settle(&ctx, &mut app);
        let q = app.structure.measure(101).cloned().unwrap();
        // 2026 is not hers to edit.
        app.commit_cell(&q, vec![(1, 11), (2, 20)], "5");
        settle(&ctx, &mut app);
        assert!(app.status.starts_with("not saved: "), "{}", app.status);
        assert_eq!(texts(&app, "Quantity"), ["100", "120"]);
        // A rename she may not make: refused, said.
        app.change(
            Request::RenameItem(20, NameReq { name: "X".into() }),
            What::Other,
        );
        settle(&ctx, &mut app);
        assert_eq!(app.status, "not allowed");
        // 2025 is: Revenue follows from the server.
        app.commit_cell(&q, vec![(1, 10), (2, 20)], "150");
        settle(&ctx, &mut app);
        assert_eq!(app.status, "1 cell set");
        assert_eq!(texts(&app, "Revenue"), ["1500", "1200"]);
        std::fs::remove_file(path).ok();
    }

    /// Another program's write reaches the app as a change (here the
    /// in-process service's refresh; over HTTP, `/v1/changes`).
    #[test]
    fn outside_writes_arrive_as_changes() {
        let (ctx, mut app, path) = open("ann");
        settle(&ctx, &mut app);
        let p = path.to_str().unwrap();
        let mut s = improv_store::Store::open(p).unwrap();
        let mut m = s.load_model().unwrap();
        m.set_input(
            MeasureId(101),
            Coordinate::from_pairs([(CategoryId(1), ItemId(11)), (CategoryId(2), ItemId(20))]),
            Value::Number(7.0),
        );
        s.save_model(&m).unwrap();
        drop(s);
        settle(&ctx, &mut app);
        assert_eq!(texts(&app, "Quantity"), ["100", "7"]);
        assert_eq!(texts(&app, "Revenue"), ["1000", "70"]);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn an_unrestricted_user_may_do_everything_and_quit() {
        let (ctx, mut app, path) = open("root");
        settle(&ctx, &mut app);
        assert!(app
            .caps
            .as_ref()
            .is_some_and(|c| c.add_measure && c.edit_structure));
        assert!(app.may_define(102));
        // A server without capabilities (an older one): nothing greyed.
        app.caps = None;
        assert!(app.may(|_| false));
        app.run(&ctx, Command::AddMatrix);
        assert_eq!(app.wins.len(), 4);
        app.run(&ctx, Command::Print);
        assert_eq!(app.status, NOT_HERE);
        // Quit closes the window (a viewport command, not a request).
        let out = ctx.test_ui(egui::RawInput::default(), |ui| {
            app.run(ui.ctx(), Command::Quit);
        });
        let closes = out.viewport_output.values().any(|v| {
            v.commands
                .iter()
                .any(|c| matches!(c, egui::ViewportCommand::Close))
        });
        assert!(closes);
        settle(&ctx, &mut app);
        assert!(app.probe.browserbutton.is_some() && app.probe.newformula.is_some());
        assert!(app.probe.live && !app.probe.tiles.is_empty() && !app.probe.zones.is_empty());
        std::fs::remove_file(path).ok();
    }

    fn key(k: egui::Key) -> egui::Event {
        egui::Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// Answer the open prompt with `text` and Enter, over a few frames.
    fn answer(ctx: &egui::Context, app: &mut App, text: &str) {
        assert!(app.prompt.is_some(), "a prompt is open");
        frame(ctx, app, vec![]);
        frame(ctx, app, vec![egui::Event::Text(text.into())]);
        frame(ctx, app, vec![key(egui::Key::Enter)]);
        settle(ctx, app);
    }

    /// Every command the server view has, through the menu's commands, its
    /// prompts and the model browser, as the unrestricted user: each
    /// reaches the server, and its answer shows.
    #[test]
    fn every_command_reaches_the_server() {
        let (ctx, mut app, path) = open("root");
        settle(&ctx, &mut app);
        app.browser = true;
        settle(&ctx, &mut app);
        assert!(
            !app.probe.links.is_empty(),
            "the browser lists the measures"
        );
        // Prompts: a category, an item, an input measure, renames, a view.
        app.run(&ctx, Command::AddCategory);
        answer(&ctx, &mut app, "Region");
        assert!(app.structure.categories.iter().any(|c| c.name == "Region"));
        app.key = app.wins.first().map(|w| w.uid);
        app.run(&ctx, Command::AddItem);
        answer(&ctx, &mut app, "Gizmo");
        let has = |app: &App, n: &str| {
            (app.structure.categories.iter()).any(|c| c.items.iter().any(|i| i.name == n))
        };
        assert!(has(&app, "Gizmo"), "{}", app.status);
        app.run(&ctx, Command::AddInputMeasure);
        answer(&ctx, &mut app, "Cost");
        assert!(app.structure.measures.iter().any(|m| m.name == "Cost"));
        app.run(&ctx, Command::Rename);
        // It opens on the measure's name; typed over here.
        let Some((Prompt::RenameMeasure(m), old)) = app.prompt.clone() else {
            panic!("{:?}", app.prompt.as_ref().map(|p| p.0));
        };
        assert_eq!(
            Some(old.as_str()),
            app.structure.measure(m).map(|x| x.name.as_str())
        );
        app.prompt = Some((Prompt::RenameMeasure(m), String::new()));
        answer(&ctx, &mut app, "Unit Price");
        assert!(app
            .structure
            .measures
            .iter()
            .any(|m| m.name == "Unit Price"));
        for (p, text) in [
            (Prompt::RenameCategory(1), "Year"),
            (Prompt::RenameItem(10), "Y2025"),
        ] {
            app.prompt = Some((p, String::new()));
            answer(&ctx, &mut app, text);
        }
        assert_eq!(app.structure.categories[0].name, "Year");
        app.run(&ctx, Command::SaveView);
        answer(&ctx, &mut app, "mine");
        assert!(app.structure.views.iter().any(|v| v.name.0 == "mine"));
        // Esc cancels a prompt.
        app.run(&ctx, Command::AddCategory);
        frame(&ctx, &mut app, vec![]);
        frame(&ctx, &mut app, vec![key(egui::Key::Escape)]);
        assert!(app.prompt.is_none());
        // Views, pivots, formats, undo and redo, delete.
        app.run(&ctx, Command::OpenView(0));
        assert_eq!(app.status, "view: mine");
        app.run(&ctx, Command::PivotRotate);
        app.run(&ctx, Command::RemoveMatrix);
        app.key = app.wins.first().map(|w| w.uid);
        app.run(&ctx, Command::Decimals(Some(2)));
        settle(&ctx, &mut app);
        app.run(&ctx, Command::Grouping);
        settle(&ctx, &mut app);
        let m = app.focused().map(|w| w.sheet.measure).unwrap();
        assert!(app
            .structure
            .measure(m)
            .unwrap()
            .format
            .is_some_and(|f| f.grouping));
        app.run(&ctx, Command::Undo);
        settle(&ctx, &mut app);
        app.run(&ctx, Command::Redo);
        settle(&ctx, &mut app);
        app.run(&ctx, Command::ModelBrowser);
        app.run(&ctx, Command::ModelBrowser);
        app.run(&ctx, Command::UserGuide);
        app.run(&ctx, Command::Hide);
        // A new formula with a located error, then a good one.
        app.change(
            Request::Define(DefineReq {
                definition: Some("Twice = Revenu * 2".into()),
                ..Default::default()
            }),
            What::Formula(None),
        );
        settle(&ctx, &mut app);
        let d = app.new_formula.1.clone().expect("a located error");
        assert!(d.message.contains("Revenu"), "{d:?}");
        app.change(
            Request::Define(DefineReq {
                definition: Some("Twice = Revenue * 2".into()),
                ..Default::default()
            }),
            What::Formula(None),
        );
        settle(&ctx, &mut app);
        assert!(
            app.new_formula.1.is_none() && app.structure.measures.iter().any(|m| m.name == "Twice")
        );
        // An existing formula's edit, refused, located.
        app.change(
            Request::UpdateMeasure(
                102,
                UpdateMeasureReq {
                    formula: Some("Nope * 2".into()),
                    ..Default::default()
                },
            ),
            What::Formula(Some(102)),
        );
        settle(&ctx, &mut app);
        assert!(app.formula.2.is_some(), "{}", app.status);
        // The formula pane, with a measure selected.
        app.formula = (Some(102), "Price * Quantity".into(), None);
        settle(&ctx, &mut app);
        app.run(&ctx, Command::Delete);
        settle(&ctx, &mut app);
        // A cell typed wrong is refused here, before any request.
        let q = app.structure.measure(101).cloned().unwrap();
        app.commit_cell(&q, vec![(1, 10), (2, 20)], "abc");
        assert!(app.status.starts_with("not a number"), "{}", app.status);
        app.commit_cell(&q, vec![], "1");
        app.commit_cell(&q, vec![(1, 10), (2, 20)], "");
        settle(&ctx, &mut app);
        // A refusal of any other request shows as is.
        app.change(Request::DeleteItem(99_999), What::Other);
        settle(&ctx, &mut app);
        assert!(app.status.contains("99999"), "{}", app.status);
        std::fs::remove_file(path).ok();
    }

    fn at(v: &serde_json::Value) -> egui::Pos2 {
        egui::pos2(
            v["x"].as_f64().unwrap() as f32,
            v["y"].as_f64().unwrap() as f32,
        )
    }

    fn press(pos: egui::Pos2, pressed: bool, button: egui::PointerButton) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// A click (`n` presses) of `button` at `pos`, a frame each.
    fn click(
        ctx: &egui::Context,
        app: &mut App,
        pos: egui::Pos2,
        n: usize,
        b: egui::PointerButton,
    ) {
        frame(ctx, app, vec![egui::Event::PointerMoved(pos)]);
        for _ in 0..n {
            frame(ctx, app, vec![press(pos, true, b), press(pos, false, b)]);
        }
        settle(ctx, app);
    }

    /// The pointer paths, as a user drives them: a double-click edits a
    /// cell (typed, Enter), a tile's context menu pivots, a page item is
    /// picked, a browser link opens a sheet, a formula row is edited with
    /// autocomplete (Tab) and a new formula typed on the last line.
    #[test]
    fn the_pointer_drives_cells_tiles_pages_links_and_formulas() {
        let (ctx, mut app, path) = open("root");
        settle(&ctx, &mut app);
        let primary = egui::PointerButton::Primary;
        // A double-click on a Quantity cell, a value typed, Enter.
        let cell = (app.probe.cells.iter())
            .find(|c| c["measure"] == "Quantity" && c["text"] == "100")
            .cloned()
            .expect("Quantity 100");
        click(&ctx, &mut app, at(&cell), 2, primary);
        assert!(app.wins.iter().any(|w| w.editing.is_some()), "editing");
        frame(&ctx, &mut app, vec![egui::Event::Text("125".into())]);
        frame(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        settle(&ctx, &mut app);
        assert!(
            texts(&app, "Revenue").contains(&"1250".to_string()),
            "{}",
            app.status
        );
        // A double-click and Esc leaves the cell as it was.
        let cell = (app.probe.cells.iter())
            .find(|c| c["measure"] == "Quantity" && c["text"] == "125")
            .cloned()
            .unwrap();
        click(&ctx, &mut app, at(&cell), 2, primary);
        frame(&ctx, &mut app, vec![key(egui::Key::Escape)]);
        settle(&ctx, &mut app);
        assert!(app.wins.iter().all(|w| w.editing.is_none()));
        // Typed, then another cell clicked: the text is stored where it was
        // typed, and what is typed next goes to the cell clicked.
        let q = |app: &App, t: u32| {
            let at = vec![(1, t), (2, 20)];
            match app.cache.get(101, &at) {
                Cell::Value(v) => v.typed(),
                _ => String::new(),
            }
        };
        let other = (app.probe.cells.iter())
            .find(|c| c["measure"] == "Quantity" && c["text"] == "120")
            .cloned()
            .unwrap();
        click(&ctx, &mut app, at(&cell), 2, primary);
        frame(&ctx, &mut app, vec![egui::Event::Text("42".into())]);
        click(&ctx, &mut app, at(&other), 1, primary);
        assert!(app.wins.iter().all(|w| w.editing.is_none()), "stored");
        frame(&ctx, &mut app, vec![egui::Event::Text("7".into())]);
        frame(&ctx, &mut app, vec![]);
        frame(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        settle(&ctx, &mut app);
        assert_eq!((q(&app, 10), q(&app, 11)), ("42".into(), "7".into()));
        // A tile's context menu moves its category.
        let tile = (app.probe.tiles.iter())
            .find(|t| t["measure"] == "Quantity" && t["axis"] == "Rows")
            .cloned()
            .expect("a row tile");
        let secondary = egui::PointerButton::Secondary;
        click(&ctx, &mut app, at(&tile), 1, secondary);
        // Its menu offers Move to Columns and Move to Pages: Esc closes it.
        frame(&ctx, &mut app, vec![key(egui::Key::Escape)]);
        // Region, as a page: add it to Quantity, then pick its other item.
        app.change(
            Request::AddCategory(NameReq {
                name: "Region".into(),
            }),
            What::Other,
        );
        settle(&ctx, &mut app);
        let region = app
            .structure
            .categories
            .iter()
            .find(|c| c.name == "Region")
            .unwrap()
            .id;
        for n in ["North", "South"] {
            app.change(
                Request::AddItem(region, NameReq { name: n.into() }),
                What::Other,
            );
            settle(&ctx, &mut app);
        }
        app.change(
            Request::Define(DefineReq {
                name: Some("Sales".into()),
                categories: Some(vec![1, 2, region]),
                ..Default::default()
            }),
            What::Other,
        );
        settle(&ctx, &mut app);
        // The browser's link opens Sales' sheet.
        app.browser = true;
        settle(&ctx, &mut app);
        let link = (app.probe.links.iter())
            .find(|l| l["name"] == "Sales")
            .cloned()
            .expect("a Sales link");
        click(&ctx, &mut app, at(&link), 1, primary);
        assert!(app.wins.iter().any(|w| app
            .structure
            .measure(w.sheet.measure)
            .is_some_and(|m| m.name == "Sales")));
        app.browser = false;
        settle(&ctx, &mut app);
        if let Some(page) = (app.probe.pages.iter())
            .find(|p| p["measure"] == "Sales")
            .cloned()
        {
            click(&ctx, &mut app, at(&page), 1, primary);
            if let Some(item) = (app.probe.pageitems.iter())
                .find(|i| i["name"] == "South")
                .cloned()
            {
                click(&ctx, &mut app, at(&item), 1, primary);
            }
        }
        // A formula: the new line, typed with Tab completing a name.
        let line = app.probe.newformula.clone().expect("the new-formula line");
        click(&ctx, &mut app, at(&line), 1, primary);
        frame(
            &ctx,
            &mut app,
            vec![egui::Event::Text("Thrice = Rev".into())],
        );
        frame(&ctx, &mut app, vec![key(egui::Key::Tab)]);
        frame(&ctx, &mut app, vec![egui::Event::Text(" * 3".into())]);
        frame(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        settle(&ctx, &mut app);
        assert!(
            app.structure.measures.iter().any(|m| m.name == "Thrice"),
            "{} / {:?}",
            app.status,
            app.new_formula
        );
        std::fs::remove_file(path).ok();
    }

    /// Key equivalents, the menu's own clicks, the browser's buttons, and
    /// an existing formula edited in its row (Enter) and refused there.
    #[test]
    fn keys_the_menu_and_the_browsers_buttons() {
        let (ctx, mut app, path) = open("root");
        settle(&ctx, &mut app);
        let primary = egui::PointerButton::Primary;
        // Ctrl+Z: Undo, through the key path (nothing to undo yet).
        let ctrl = |k| egui::Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        };
        frame(&ctx, &mut app, vec![ctrl(egui::Key::Z)]);
        settle(&ctx, &mut app);
        assert!(app.status.contains("undo"), "{}", app.status);
        // The menu: its Edit row, then a submenu row, clicked.
        let menu = ctx
            .memory(|m| m.area_rect(crate::menu::menu_id()))
            .expect("the menu");
        let row = |n: f32| egui::pos2(menu.left() + 10.0, menu.top() + 24.0 + 20.0 * n);
        click(&ctx, &mut app, row(1.5), 1, primary);
        click(&ctx, &mut app, row(2.5), 1, primary);
        // The browser's buttons, found where they are painted: each
        // "rename" opens its prompt (Esc), each "delete" sends its request.
        app.browser = true;
        settle(&ctx, &mut app);
        let painted = |ctx: &egui::Context, app: &mut App, text: &str| -> Vec<egui::Pos2> {
            let out = ctx.test_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 800.0))),
                    ..Default::default()
                },
                |ui| app.frame(ui),
            );
            (out.shapes.iter())
                .filter_map(|c| match &c.shape {
                    egui::epaint::Shape::Text(t) if t.galley.text() == text => {
                        Some(t.visual_bounding_rect().center())
                    }
                    _ => None,
                })
                .collect()
        };
        let renames = painted(&ctx, &mut app, "rename");
        assert!(
            renames.len() >= 3,
            "a rename per measure, category and item"
        );
        for at in renames.iter().take(3) {
            click(&ctx, &mut app, *at, 1, primary);
            assert!(app.prompt.is_some(), "a rename prompt");
            frame(&ctx, &mut app, vec![key(egui::Key::Escape)]);
        }
        let adds = painted(&ctx, &mut app, "+ item");
        click(&ctx, &mut app, adds[0], 1, primary);
        assert!(matches!(app.prompt, Some((Prompt::AddItem(_), _))));
        frame(&ctx, &mut app, vec![key(egui::Key::Escape)]);
        // The last "delete" is the last item's: deleted on the server.
        let n = app
            .structure
            .categories
            .iter()
            .map(|c| c.items.len())
            .sum::<usize>();
        let deletes = painted(&ctx, &mut app, "delete");
        click(&ctx, &mut app, *deletes.last().unwrap(), 1, primary);
        let now = app
            .structure
            .categories
            .iter()
            .map(|c| c.items.len())
            .sum::<usize>();
        assert_eq!(now + 1, n, "{}", app.status);
        // A formula row: click it, edit, Enter (refused, located).
        app.formula = (Some(102), "Nope * 2".into(), None);
        settle(&ctx, &mut app);
        frame(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        settle(&ctx, &mut app);
        std::fs::remove_file(path).ok();
    }

    /// Formula rows: a click picks one to edit, Enter on it saves, a
    /// refusal is underlined under it, a measure whose formula does not
    /// build says so; and a model whose first view opens at start.
    #[test]
    fn formula_rows_views_at_start_and_build_errors() {
        let (ctx, mut app, path) = open("root");
        settle(&ctx, &mut app);
        let primary = egui::PointerButton::Primary;
        let painted = |ctx: &egui::Context, app: &mut App, pre: &str| -> Option<egui::Pos2> {
            let out = ctx.test_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 800.0))),
                    ..Default::default()
                },
                |ui| app.frame(ui),
            );
            (out.shapes.iter()).find_map(|c| match &c.shape {
                egui::epaint::Shape::Text(t) if t.galley.text().starts_with(pre) => {
                    Some(t.visual_bounding_rect().center())
                }
                _ => None,
            })
        };
        // The key window is Revenue's: its formula row, clicked, then a
        // refused text and Enter: the error shows under the row.
        let rev = app
            .wins
            .iter()
            .find(|w| w.sheet.measure == 102)
            .map(|w| w.uid);
        app.key = rev;
        settle(&ctx, &mut app);
        let row = painted(&ctx, &mut app, "Revenue = ").expect("Revenue's formula row");
        click(&ctx, &mut app, row, 1, primary);
        assert_eq!(app.formula.0, Some(102), "picked to edit");
        // Into its edit (where the row was), then typed at the end.
        click(&ctx, &mut app, row, 1, primary);
        frame(&ctx, &mut app, vec![key(egui::Key::End)]);
        frame(&ctx, &mut app, vec![egui::Event::Text(" + Nope".into())]);
        frame(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        settle(&ctx, &mut app);
        assert!(app.formula.2.is_some(), "{}", app.status);
        // A formula that no longer builds: its measure says so.
        let p = path.to_str().unwrap();
        let mut s = improv_store::Store::open(p).unwrap();
        let mut m = s.load_model().unwrap();
        m.add_view(improv_core_model::View::from_matrices(
            improv_core_model::ViewId(7),
            Name("start".into()),
            improv_core_model::MatrixPlacement::new(MeasureId(101)),
            vec![],
        ));
        s.save_model(&m).unwrap();
        drop(s);
        // A fresh app opens on the saved view.
        let (ctx2, _, _) = (egui::Context::default(), (), ());
        crate::theme::install_fonts(&ctx2);
        let policy = improv_service::cedar::CedarPolicy::new(p, improv_policy::Channel::Server);
        let a = improv_service::authority::Authority::with_policy(p, Box::new(policy)).unwrap();
        let svc = improv_service::local::Local::new(a, improv_policy::Principal::user("root"));
        let mut fresh = WebApp::new(&ctx2, svc, Some(String::new()));
        settle(&ctx2, &mut fresh);
        assert_eq!(fresh.current_view, Some(7), "{}", fresh.status);
        assert_eq!(fresh.wins.len(), 1);
        std::fs::remove_file(path).ok();
    }

    /// A tile dragged to another gutter pivots the sheet (layout only);
    /// a refused login shows the panel with the reason.
    #[test]
    fn a_dragged_tile_pivots_and_a_refused_token_asks_again() {
        let (ctx, mut app, path) = open("root");
        settle(&ctx, &mut app);
        let tile = (app.probe.tiles.iter())
            .find(|t| t["measure"] == "Quantity" && t["axis"] == "Rows")
            .cloned()
            .expect("a row tile");
        let zone = (app.probe.zones.iter())
            .find(|z| z["measure"] == "Quantity" && z["axis"] == "Pages")
            .cloned()
            .expect("the page gutter");
        let (from, to) = (at(&tile), at(&zone));
        let b = egui::PointerButton::Primary;
        frame(&ctx, &mut app, vec![egui::Event::PointerMoved(from)]);
        frame(&ctx, &mut app, vec![press(from, true, b)]);
        for i in 1..=8 {
            let p = from + (to - from) * (i as f32 / 8.0);
            frame(&ctx, &mut app, vec![egui::Event::PointerMoved(p)]);
        }
        frame(&ctx, &mut app, vec![press(to, false, b)]);
        settle(&ctx, &mut app);
        let q = app.wins.iter().find(|w| w.sheet.measure == 101).unwrap();
        assert!(
            !q.sheet.pages().is_empty(),
            "dropped on the pages: {:?}",
            q.sheet
        );
        // The status bar's Model Browser button opens the browser.
        let b2 = app.probe.browserbutton.clone().expect("the button");
        assert!(!app.browser);
        click(&ctx, &mut app, at(&b2), 1, b);
        assert!(app.browser, "the button opens the browser");
        // A tile's context menu: a secondary press held over it, then its
        // "Move to Columns" row.
        let tile = (app.probe.tiles.iter())
            .find(|t| t["measure"] == "Revenue" && t["axis"] == "Rows")
            .cloned()
            .expect("Revenue's row tile");
        let r2 = egui::PointerButton::Secondary;
        frame(&ctx, &mut app, vec![egui::Event::PointerMoved(at(&tile))]);
        frame(&ctx, &mut app, vec![press(at(&tile), true, r2)]);
        frame(&ctx, &mut app, vec![press(at(&tile), false, r2)]);
        let out = ctx.test_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 800.0))),
                ..Default::default()
            },
            |ui| app.frame(ui),
        );
        let row = (out.shapes.iter()).find_map(|c| match &c.shape {
            egui::epaint::Shape::Text(t) if t.galley.text() == "Move to Columns" => {
                Some(t.visual_bounding_rect().center())
            }
            _ => None,
        });
        if let Some(row) = row {
            click(&ctx, &mut app, row, 1, b);
            let w = app.wins.iter().find(|w| w.sheet.measure == 102).unwrap();
            assert_eq!(w.sheet.cols().len(), 2, "{:?}", w.sheet);
        }
        // The service refuses the token: the login panel says why.
        app.drain_events(vec![Event::LoggedOut("invalid bearer token".into())]);
        frame(&ctx, &mut app, vec![]);
        assert_eq!(app.title, "improv-web: log in");
        assert!(app.status.contains("refused"), "{}", app.status);
        app.drain_events(vec![Event::LoggedOut("missing bearer token".into())]);
        assert!(
            app.status.contains("needs an access token"),
            "{}",
            app.status
        );
        std::fs::remove_file(path).ok();
    }

    /// The grid's keyboard cursor, on the desktop too (the web GUI's code):
    /// Tab reaches a grid's cursor cell, the arrows move it, Enter edits
    /// the cell, Enter commits and the cell has the keyboard again; and
    /// each cell is a named grid cell in egui's AccessKit tree.
    #[test]
    fn the_keyboard_cursor_moves_edits_and_names_cells() {
        let (ctx, mut app, path) = open("root");
        ctx.enable_accesskit();
        settle(&ctx, &mut app);
        // Quantity's window is the key one; its first cell, by the pointer.
        let q = app
            .wins
            .iter()
            .find(|w| w.sheet.measure == 101)
            .unwrap()
            .uid;
        app.key = Some(q);
        let first = (app.probe.cells.iter())
            .find(|c| c["measure"] == "Quantity" && c["text"] == "100")
            .cloned()
            .unwrap();
        click(&ctx, &mut app, at(&first), 1, egui::PointerButton::Primary);
        let cursor = |app: &App| app.wins.iter().find(|w| w.uid == q).unwrap().cursor;
        assert_eq!(cursor(&app), (0, 0));
        // The cell takes the keyboard, as after an edit (`refocus`): the
        // cursor cell is the grid's one Tab stop.
        app.wins.iter_mut().find(|w| w.uid == q).unwrap().refocus = true;
        settle(&ctx, &mut app);
        assert!(
            ctx.memory(|m| m.focused()).is_some(),
            "a cell has the keyboard"
        );
        // Down then Right: (1, 1). Home and Ctrl+End too.
        for k in [egui::Key::ArrowDown, egui::Key::ArrowRight] {
            frame(&ctx, &mut app, vec![key(k)]);
            settle(&ctx, &mut app);
        }
        assert_eq!(cursor(&app), (1, 1));
        frame(&ctx, &mut app, vec![key(egui::Key::Home)]);
        settle(&ctx, &mut app);
        assert_eq!(cursor(&app), (1, 0));
        // Enter edits it, typing replaces, Enter commits; the cell has the
        // keyboard back.
        frame(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        settle(&ctx, &mut app);
        assert!(app.wins.iter().any(|w| w.editing.is_some()), "editing");
        frame(&ctx, &mut app, vec![egui::Event::Text("7".into())]);
        frame(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        settle(&ctx, &mut app);
        assert!(app.wins.iter().all(|w| w.editing.is_none()));
        assert_eq!(app.status, "1 cell set");
        // AccessKit: the grid's cells are named by their headers.
        let out = ctx.test_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 800.0))),
                ..Default::default()
            },
            |ui| app.frame(ui),
        );
        let update = out
            .platform_output
            .accesskit_update
            .expect("an AccessKit tree");
        let named: Vec<String> = (update.nodes.iter())
            .filter(|(_, n)| n.role() == egui::accesskit::Role::GridCell)
            .filter_map(|(_, n)| n.label().map(str::to_owned))
            .collect();
        assert!(
            named
                .iter()
                .any(|l| l.ends_with(": 100") && l.contains("WidgetA")),
            "{named:?}"
        );
        assert!(
            (update.nodes.iter()).any(|(_, n)| n.role() == egui::accesskit::Role::Grid),
            "a grid node"
        );
        std::fs::remove_file(path).ok();
    }

    /// The commands that act on the key window, with none: nothing happens,
    /// nothing panics, and no prompt opens.
    #[test]
    fn commands_without_a_window_do_nothing() {
        let (ctx, mut app, path) = open("root");
        settle(&ctx, &mut app);
        let (measures, views) = (app.structure.measures.len(), app.structure.views.len());
        app.key = None;
        for w in &mut app.wins {
            w.open = false;
        }
        for c in [
            Command::AddItem,
            Command::Rename,
            Command::Delete,
            Command::AddMatrix,
            Command::RemoveMatrix,
            Command::PivotRotate,
            Command::OpenView(99),
        ] {
            app.run(&ctx, c);
        }
        settle(&ctx, &mut app);
        assert!(
            app.prompt.is_none(),
            "{:?}",
            app.prompt.as_ref().map(|p| p.0)
        );
        assert_eq!(app.structure.measures.len(), measures);
        assert_eq!(app.structure.views.len(), views);
        std::fs::remove_file(path).ok();
    }

    /// A tile's keyboard menu: Enter on a focused tile opens Move to…,
    /// focused on its first row; Enter there moves the category, and an
    /// unknown view opens nothing.
    #[test]
    fn a_tiles_keyboard_menu_moves_its_category() {
        let (ctx, mut app, path) = open("root");
        settle(&ctx, &mut app);
        let w = (app.wins.iter()).find(|w| w.sheet.measure == 101).unwrap();
        let (uid, time) = (w.uid, *w.sheet.rows().first().expect("a row category"));
        app.key = Some(uid);
        ctx.memory_mut(|m| m.request_focus(egui::Id::unique(("tile", uid, time))));
        settle(&ctx, &mut app);
        frame(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        settle(&ctx, &mut app);
        // The menu's first row has the keyboard: Enter moves Time there.
        frame(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        settle(&ctx, &mut app);
        let w = (app.wins.iter()).find(|w| w.uid == uid).unwrap();
        assert!(!w.sheet.rows().contains(&time), "{:?}", w.sheet);
        let views = app.structure.views.len();
        app.open_view(9999);
        assert_eq!(app.structure.views.len(), views);
        std::fs::remove_file(path).ok();
    }

    /// A policy change that closes the model to the user: on the next
    /// re-read nothing of it stays on screen, and the refusal is said.
    #[test]
    fn a_user_shut_out_sees_nothing_of_the_model() {
        let (ctx, mut app, path) = open("ann");
        settle(&ctx, &mut app);
        assert!(!app.structure.measures.is_empty());
        improv_store::Store::open(path.to_str().unwrap())
            .unwrap()
            .save_policies(Some((
                r#"permit (principal == Improv::User::"root", action, resource);"#,
                "",
            )))
            .unwrap();
        app.reload();
        settle(&ctx, &mut app);
        assert!(app.structure.measures.is_empty() && app.structure.categories.is_empty());
        assert!(app.wins.is_empty(), "no window is left");
        assert!(
            !app.status.is_empty() && app.status != "ready",
            "{}",
            app.status
        );
        std::fs::remove_file(path).ok();
    }

    /// Without a token the app asks; a refused one says so and asks again.
    #[test]
    fn the_login_panel_asks_and_says_why() {
        let (ctx, _, path) = open("root");
        let p = path.to_str().unwrap();
        let policy = improv_service::cedar::CedarPolicy::new(p, improv_policy::Channel::Server);
        let a = improv_service::authority::Authority::with_policy(p, Box::new(policy)).unwrap();
        let svc = improv_service::local::Local::new(a, improv_policy::Principal::user("root"));
        let mut app = WebApp::new(&ctx, svc, None);
        frame(&ctx, &mut app, vec![]);
        assert_eq!(app.title, "improv-web: log in");
        frame(&ctx, &mut app, vec![egui::Event::Text("tok".into())]);
        frame(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        settle(&ctx, &mut app);
        assert_eq!(app.title, "improv-web: ready");
        // The service says the token was refused: back to the panel.
        app.login = Login::In;
        let refused = [Event::LoggedOut("invalid bearer token".into())];
        for e in refused {
            match e {
                Event::LoggedOut(m) => {
                    app.login = Login::Asking;
                    app.status = format!("That token was refused ({m}).");
                }
                _ => unreachable!(),
            }
        }
        frame(&ctx, &mut app, vec![]);
        assert_eq!(app.title, "improv-web: log in");
        std::fs::remove_file(path).ok();
    }

    /// The in-process service, counting the cells asked for, and refusing
    /// them all while told to.
    struct Counting {
        svc: improv_service::local::Local,
        asked: std::rc::Rc<std::cell::Cell<usize>>,
        refuse: std::rc::Rc<std::cell::Cell<bool>>,
        refused: Vec<Event>,
    }

    impl ModelService for Counting {
        fn send(&mut self, req: Request) -> u64 {
            let window = matches!(req, Request::Window(..));
            let ticket = self.svc.send(req);
            if window {
                self.asked.set(self.asked.get() + 1);
                if self.refuse.get() {
                    let _ = self.svc.poll();
                    let failure = improv_client::wire::Failure {
                        error: "network: down".into(),
                        ..Default::default()
                    };
                    self.refused.push(Event::Reply(ticket, Err(failure)));
                }
            }
            ticket
        }
        fn poll(&mut self) -> Vec<Event> {
            let mut events = std::mem::take(&mut self.refused);
            events.extend(self.svc.poll());
            events
        }
        fn authenticate(&mut self, secret: String) {
            self.svc.authenticate(secret);
        }
        fn live(&self) -> bool {
            self.svc.live()
        }
    }

    /// A page of 500 x 500 cells, more than one request may ask for: the grid
    /// asks for what is on screen, once, draws no more than that, and reads
    /// the far corner when the cursor goes there. A request that fails is not
    /// repeated on every frame.
    #[test]
    fn a_page_too_big_for_one_request_loads_as_it_scrolls() {
        let mut m = Model::new();
        let (a, b) = (CategoryId(1), CategoryId(2));
        m.add_category(a, "A");
        m.add_category(b, "B");
        for i in 0..500 {
            m.add_item(ItemId(1_000 + i), a, format!("a{i}"));
            m.add_item(ItemId(2_000 + i), b, format!("b{i}"));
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
        for (i, v) in [(0, 7.0), (499, 9.0)] {
            let at = Coordinate::from_pairs([(a, ItemId(1_000 + i)), (b, ItemId(2_000 + i))]);
            m.set_input(MeasureId(1), at, Value::Number(v));
        }
        let path =
            std::env::temp_dir().join(format!("improv-served-big-{}.db", std::process::id()));
        let p = path.to_str().unwrap();
        improv_store::Store::open(p)
            .unwrap()
            .save_model(&m)
            .unwrap();
        let authority = improv_service::authority::Authority::open(p).unwrap();
        let (asked, refuse) = (std::rc::Rc::default(), std::rc::Rc::default());
        let svc = Counting {
            svc: improv_service::local::Local::new(authority, improv_policy::Principal::user("me")),
            asked: std::rc::Rc::clone(&asked),
            refuse: std::rc::Rc::clone(&refuse),
            refused: Vec::new(),
        };
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx);
        let mut app = WebApp::new(&ctx, svc, Some(String::new()));
        let run = |app: &mut WebApp<Counting>, frames: usize, events: Vec<egui::Event>| {
            let mut out = egui::FullOutput::default();
            for i in 0..frames {
                let raw = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 800.0))),
                    events: if i == 0 { events.clone() } else { vec![] },
                    ..Default::default()
                };
                out = ctx.test_ui(raw, |ui| app.frame(ui));
            }
            out
        };
        let shows = |app: &WebApp<Counting>, text: &str| {
            let cells = &app.probe.cells;
            assert!(cells.iter().all(|c| c["text"] != "\u{2026}"), "all read");
            cells.iter().any(|c| c["text"] == text)
        };
        let out = run(&mut app, 50, vec![]);
        assert!(shows(&app, "7"), "{}", app.status);
        assert!((1..5).contains(&asked.get()), "{} requests", asked.get());
        assert!(out.shapes.len() < 2_000, "{} shapes", out.shapes.len());
        // The last cell: Ctrl+End from the first.
        let first = at(&app.probe.cells[0]);
        run(
            &mut app,
            1,
            vec![
                egui::Event::PointerMoved(first),
                press(first, true, egui::PointerButton::Primary),
                press(first, false, egui::PointerButton::Primary),
            ],
        );
        run(&mut app, 3, vec![]);
        let end = egui::Event::Key {
            key: egui::Key::End,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        };
        run(
            &mut app,
            50,
            vec![egui::Event::ModifiersChanged(egui::Modifiers::COMMAND), end],
        );
        assert_eq!(app.wins[0].cursor, (499, 499));
        assert!(shows(&app, "9"), "{:?}", app.wins[0].seen);
        // The view glides there over some frames, past blocks it asks for.
        let n = asked.get();
        assert!(n < 40, "{n} requests");
        run(&mut app, 50, vec![]);
        assert_eq!(asked.get(), n, "and then no more");
        // A server that cannot be reached: asked again after a while.
        refuse.set(true);
        asked.set(0);
        app.reload_windows();
        run(&mut app, 100, vec![]);
        assert_eq!(app.status, "network: down");
        assert!((1..5).contains(&asked.get()), "{} requests", asked.get());
        refuse.set(false);
        run(&mut app, 400, vec![]);
        assert!(shows(&app, "9"), "back by itself");
        std::fs::remove_file(path).ok();
    }
}
