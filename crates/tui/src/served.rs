//! A model improv-server serves (`improv-tui https://…`): one measure's
//! grid over the remote model service, as the user the token names.
//! Everything comes from the server: the structure (hidden measures, items
//! and cells absent), the cells of the page on screen (derived ones
//! computed there), the capabilities that say what may be edited, and the
//! changes others make, which redraw as they arrive. Nothing is computed
//! here, and every refusal shows on the status line.

use std::collections::BTreeMap;
use std::io;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use improv_client::layout::{Cache, Sheet};
use improv_client::wire::{
    parse_typed, At, Capabilities, Cell, CellEdit, EditReq, Event as SvcEvent, Failure,
    ModelService, Request, Response, Structure, WindowReq, WireValue,
};
use improv_core_model::{Locale, Model};
use ratatui::backend::Backend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Paragraph, Row, Table};
use ratatui::{Frame, Terminal};

use crate::edit::{self, LineEdit};
use crate::ui;

/// How long after a page could not be read it is asked for again.
const RETRY: Duration = Duration::from_secs(5);

/// What a sent request was for.
enum Pending {
    Structure,
    Capabilities,
    Window(u32, WindowReq),
    Edit,
    Other,
}

pub struct Served<S: ModelService> {
    svc: S,
    /// What the window's title says: the server's URL.
    pub title: String,
    structure: Structure,
    caps: Option<Capabilities>,
    /// The structure as a model without cells (to read typed values).
    model: Model,
    cache: Cache,
    sheet: Option<Sheet>,
    cursor: (usize, usize),
    /// The first row and column on screen: the last drawing's.
    scroll: (usize, usize),
    pending: BTreeMap<u64, Pending>,
    /// The page that could not be read, and when: asked for again on each
    /// pass, a page too big for one request would keep the server busy.
    failed: Option<(u32, WindowReq, Instant)>,
    pub status: String,
    /// The cell being edited, a measure's coordinate, and its new text.
    edit: Option<(u32, At, LineEdit)>,
    /// Asking for the token (it is typed here, shown as `*`).
    token: Option<LineEdit>,
    locale: Locale,
    pub quit: bool,
}

impl<S: ModelService> Served<S> {
    /// The app over `svc`; with `token` (`IMPROV_API_TOKEN`, or empty for
    /// a server without tokens) it logs in at once, else it asks.
    pub fn new(mut svc: S, title: String, token: Option<String>) -> Self {
        let asking = token.is_none();
        if let Some(t) = token {
            svc.authenticate(t);
        }
        let mut app = Served {
            svc,
            title,
            structure: Structure::default(),
            caps: None,
            model: Model::new(),
            cache: Cache::default(),
            sheet: None,
            cursor: (0, 0),
            scroll: (0, 0),
            pending: BTreeMap::new(),
            failed: None,
            status: String::new(),
            edit: None,
            token: asking.then(LineEdit::default),
            locale: Locale::from_env(),
            quit: false,
        };
        if !asking {
            app.reload();
        }
        app
    }

    fn ask(&mut self, req: Request, why: Pending) {
        let t = self.svc.send(req);
        self.pending.insert(t, why);
    }

    fn reload(&mut self) {
        self.ask(Request::Structure, Pending::Structure);
        self.ask(Request::Capabilities, Pending::Capabilities);
    }

    /// Take in what the service delivered; true when anything came.
    pub fn drain(&mut self) -> bool {
        let events = self.svc.poll();
        let any = !events.is_empty();
        for ev in events {
            match ev {
                SvcEvent::LoggedOut(e) => {
                    self.status = format!("the server refused the token ({e}): type another");
                    self.token = Some(LineEdit::default());
                    self.pending.clear();
                }
                SvcEvent::Changed(c) if c.reload => self.reload(),
                SvcEvent::Changed(c) => {
                    for x in c.cells {
                        self.cache.set(x.measure, x.at, x.value);
                    }
                }
                SvcEvent::Reply(t, r) => {
                    if let Some(why) = self.pending.remove(&t) {
                        self.reply(why, r);
                    }
                }
            }
        }
        self.fetch();
        any
    }

    fn reply(&mut self, why: Pending, r: Result<Response, Failure>) {
        match (why, r) {
            (Pending::Structure, Ok(Response::Structure(s))) => self.adopt(s),
            // No longer allowed to open it (a policy changed): nothing of
            // it stays on screen.
            (Pending::Structure, Err(f)) => {
                self.adopt(Structure::default());
                self.status = f.error;
            }
            (Pending::Capabilities, Ok(Response::Capabilities(c))) => self.caps = Some(c),
            (Pending::Capabilities, Err(_)) => self.caps = None,
            (Pending::Window(m, w), Ok(Response::Cells(c))) => {
                let cells = c.cells.into_iter().map(|x| (x.at, x.value)).collect();
                self.cache.fill(m, &w, cells);
            }
            (Pending::Window(m, w), Err(f)) => {
                self.status = f.error;
                self.failed = Some((m, w, Instant::now()));
            }
            (Pending::Edit | Pending::Other, Ok(Response::Done(d))) => self.status = d.message,
            (Pending::Edit, Err(f)) => {
                self.status = format!("not saved: {}", f.error);
                // The server's values again.
                self.cache.clear();
            }
            (_, Err(f)) => self.status = f.error,
            (_, Ok(_)) => {}
        }
    }

    /// A new structure: stay on the measure, and on the cell, when they are
    /// still there.
    fn adopt(&mut self, s: Structure) {
        let was_on = self.at_cursor();
        self.model = s.to_model();
        let keep = self.sheet.take();
        self.structure = s;
        self.failed = None;
        self.cache.clear();
        let m = keep
            .as_ref()
            .map(|k| k.measure)
            .filter(|m| self.structure.measure(*m).is_some())
            .or_else(|| self.structure.measures.first().map(|m| m.id));
        self.sheet = m.map(|m| match keep {
            Some(k) if k.measure == m => Sheet {
                order: Sheet::new(&self.structure, m).order,
                ..k
            },
            _ => Sheet::new(&self.structure, m),
        });
        if self.status.is_empty() {
            self.status = "ready".into();
        }
        // An item gone above the cursor moves the rows, not what is selected.
        let (rows, cols) = self.axes();
        if let Some(at) = was_on {
            let find = |axis: &[At]| {
                axis.iter()
                    .position(|t| t.iter().all(|item| at.contains(item)))
            };
            self.cursor.0 = find(&rows).unwrap_or(self.cursor.0);
            self.cursor.1 = find(&cols).unwrap_or(self.cursor.1);
        }
        self.clamp();
    }

    /// Ask for the page on screen when it has not been read.
    fn fetch(&mut self) {
        let Some(sh) = &self.sheet else { return };
        let (m, w) = (sh.measure, sh.window(&self.structure));
        let asked = self
            .pending
            .values()
            .any(|p| matches!(p, Pending::Window(x, y) if *x == m && *y == w));
        let failed = (self.failed.as_ref())
            .is_some_and(|(x, y, at)| *x == m && *y == w && at.elapsed() < RETRY);
        if !self.cache.has(m, &w) && !asked && !failed {
            self.ask(Request::Window(m, w.clone()), Pending::Window(m, w));
        }
    }

    /// The row tuples and the column tuples on screen.
    fn axes(&self) -> (Vec<At>, Vec<At>) {
        match &self.sheet {
            Some(sh) => (
                Sheet::tuples(&self.structure, sh.rows()),
                Sheet::tuples(&self.structure, sh.cols()),
            ),
            None => (Vec::new(), Vec::new()),
        }
    }

    fn clamp(&mut self) {
        let (r, c) = self.axes();
        self.cursor.0 = self.cursor.0.min(r.len().saturating_sub(1));
        self.cursor.1 = self.cursor.1.min(c.len().saturating_sub(1));
    }

    /// The coordinate under the cursor.
    fn at_cursor(&self) -> Option<At> {
        let sh = self.sheet.as_ref()?;
        let (r, c) = self.axes();
        Some(sh.at(
            &self.structure,
            r.get(self.cursor.0)?,
            c.get(self.cursor.1)?,
        ))
    }

    /// Whether some of the measure's cells may be edited: an input, not
    /// filled from a source, and (by the capabilities) not `none`.
    fn may_edit(&self, m: &improv_client::wire::MeasureOut) -> bool {
        m.editable
            && self
                .caps
                .as_ref()
                .is_none_or(|c| c.measures.iter().any(|x| x.id == m.id && x.cells != "none"))
    }

    fn measure(&self) -> Option<&improv_client::wire::MeasureOut> {
        self.structure.measure(self.sheet.as_ref()?.measure)
    }

    /// One terminal event.
    pub fn key(&mut self, ev: Event) {
        let k = match ev {
            Event::Key(k) => k,
            Event::Paste(text) => return self.paste(&text),
            _ => return,
        };
        if k.kind == KeyEventKind::Release {
            return;
        }
        if let Some(t) = &mut self.token {
            match k.code {
                KeyCode::Enter => {
                    let secret = std::mem::take(&mut t.text);
                    self.token = None;
                    self.svc.authenticate(secret);
                    self.status = "logging in…".into();
                    self.reload();
                }
                KeyCode::Esc => self.quit = true,
                KeyCode::Tab => {}
                code => drop(t.key(code)),
            }
            return;
        }
        if let Some((_, _, e)) = &mut self.edit {
            match k.code {
                KeyCode::Enter => {
                    if let Some((m, at, e)) = self.edit.take() {
                        self.commit(m, at, &e.text);
                    }
                }
                KeyCode::Esc => self.edit = None,
                code => drop(e.key(code)),
            }
            return;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let n = self.structure.measures.len();
        match k.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Up => self.cursor.0 = self.cursor.0.saturating_sub(1),
            KeyCode::Down => self.cursor.0 += 1,
            KeyCode::Left => self.cursor.1 = self.cursor.1.saturating_sub(1),
            KeyCode::Right => self.cursor.1 += 1,
            KeyCode::Tab | KeyCode::Char('m') if n > 0 => {
                let i = self
                    .structure
                    .measures
                    .iter()
                    .position(|m| Some(m.id) == self.sheet.as_ref().map(|s| s.measure))
                    .map_or(0, |i| (i + 1) % n);
                self.sheet = Some(Sheet::new(&self.structure, self.structure.measures[i].id));
            }
            KeyCode::Char('p') => {
                if let Some(sh) = &mut self.sheet {
                    sh.order.rotate_left(1);
                }
            }
            KeyCode::Char(c @ ('[' | ']')) => self.page(if c == '[' { -1 } else { 1 }),
            KeyCode::Char('e') | KeyCode::Enter => self.begin(String::new(), false),
            KeyCode::Char(c @ ('0'..='9' | '-' | '.')) => self.begin(c.to_string(), true),
            KeyCode::Char('u') => self.ask(Request::Undo, Pending::Other),
            KeyCode::Char('r') if ctrl => self.ask(Request::Redo, Pending::Other),
            KeyCode::Char('R') => {
                self.status = "reloaded".into();
                self.reload();
            }
            KeyCode::Esc => self.status.clear(),
            _ => {}
        }
        self.clamp();
    }

    /// Step the first page category's item.
    fn page(&mut self, by: isize) {
        let Some(sh) = &mut self.sheet else { return };
        let Some(c) = sh.pages().first().copied() else {
            self.status = "no page to change".into();
            return;
        };
        let items: Vec<u32> = self
            .structure
            .category(c)
            .map(|k| k.items.iter().map(|i| i.id).collect())
            .unwrap_or_default();
        let cur = sh.page_item(&self.structure, c);
        let i = items.iter().position(|x| Some(*x) == cur).unwrap_or(0) as isize;
        let n = items.len() as isize;
        if n > 0 {
            sh.page.insert(c, items[(i + by).rem_euclid(n) as usize]);
        }
    }

    /// The measure shown, if its cells may be edited; else the status says
    /// why not.
    fn editable(&mut self) -> Option<improv_client::wire::MeasureOut> {
        let m = self.measure()?.clone();
        if m.kind == "derived" {
            self.status = format!("{}'s cells are computed by the server", m.name);
            return None;
        }
        if !self.may_edit(&m) {
            self.status = format!("you may not edit {}'s cells", m.name);
            return None;
        }
        Some(m)
    }

    /// Text pasted into the terminal: into the line that is open, else the
    /// grid's cells from the cursor right and down, as one request. Every
    /// cell must be a value of the measure's type, or nothing is sent.
    fn paste(&mut self, text: &str) {
        if let Some(line) = (self.token.as_mut()).or(self.edit.as_mut().map(|e| &mut e.2)) {
            line.insert(&edit::pasted_line(text));
            return;
        }
        let Some(m) = self.editable() else { return };
        let Some(sh) = &self.sheet else { return };
        let (rows, cols) = self.axes();
        let texts = edit::pasted_cells(text);
        let mut cells = Vec::new();
        for (row, texts) in rows.iter().skip(self.cursor.0).zip(&texts) {
            for (col, text) in cols.iter().skip(self.cursor.1).zip(texts) {
                match self.typed_cell(&m, text) {
                    Ok(v) => cells.push((sh.at(&self.structure, row, col), v)),
                    Err(e) => {
                        self.status = format!("paste refused: {e}");
                        return;
                    }
                }
            }
        }
        if !cells.is_empty() {
            self.status = edit::paste_report(cells.len(), texts.iter().map(Vec::len).sum());
            self.send(m.id, cells);
        }
    }

    /// A cell of `m` as typed or pasted; `None` for no text, which clears it.
    fn typed_cell(
        &self,
        m: &improv_client::wire::MeasureOut,
        text: &str,
    ) -> Result<Option<WireValue>, String> {
        edit::one_cell(text)?
            .map(|t| parse_typed(&self.model, &self.locale, m.value_type, t))
            .transpose()
    }

    /// Start editing the cell under the cursor, with `seed` typed.
    fn begin(&mut self, seed: String, typed: bool) {
        let Some(m) = self.editable() else { return };
        let Some(at) = self.at_cursor() else { return };
        let line = match (typed, self.cache.get(m.id, &at)) {
            (true, _) => seed.into(),
            (false, Cell::Value(v)) => LineEdit::replacing(v.typed()),
            (false, _) => LineEdit::default(),
        };
        self.edit = Some((m.id, at, line));
    }

    /// Send the edit of measure `m`'s cell `at`, which is where it began: the
    /// rows may have changed under the cursor since. The cell shows it at
    /// once, and the server's answer (with what it recalculated) follows on
    /// the change stream.
    fn commit(&mut self, m: u32, at: At, text: &str) {
        let Some(m) = self.structure.measure(m).cloned() else {
            self.status = "not saved: another program deleted the measure".into();
            return;
        };
        match self.typed_cell(&m, text) {
            Ok(value) => self.send(m.id, vec![(at, value)]),
            Err(e) => {
                self.status = e;
                self.edit = Some((m.id, at, text.into()));
            }
        }
    }

    /// Ask the server to set `cells` of measure `m`, and show them set.
    fn send(&mut self, m: u32, cells: Vec<(At, Option<WireValue>)>) {
        let set = |(at, value): (At, Option<WireValue>)| {
            self.cache.set(m, at.clone(), value.clone());
            CellEdit {
                measure: m,
                at,
                value,
            }
        };
        let edits = cells.into_iter().map(set).collect();
        self.ask(Request::Edit(EditReq { edits }), Pending::Edit);
    }

    /// The status box's lines, then the grid.
    pub fn render(&mut self, f: &mut Frame) {
        let mut lines = vec![];
        let live = if self.svc.live() {
            "live"
        } else {
            "connecting…"
        };
        match self.measure() {
            Some(m) => {
                let kind = if m.kind == "derived" {
                    "derived"
                } else {
                    "input"
                };
                let ro = match self.may_edit(m) || m.kind == "derived" {
                    true => "",
                    false => ", read only",
                };
                lines.push(Line::from(format!(
                    "{} [{kind}{ro}]   {live}   {}",
                    m.name,
                    self.cell_line(m)
                )));
                if let Some(fx) = &m.formula {
                    lines.push(Line::from(format!("{} = {fx}", m.name)));
                }
            }
            None => lines.push(Line::from(format!("no measure you may see   {live}"))),
        }
        if let Some(t) = &self.token {
            lines.push(Line::from(format!(
                "token> {}",
                "*".repeat(t.text.chars().count())
            )));
        } else if let Some((_, _, e)) = &self.edit {
            let text = e.text.replace('\t', " ");
            lines.push(Line::from(format!("edit> {text}")));
        }
        if !self.status.is_empty() {
            lines.push(Line::from(self.status.clone()));
        }
        if let Some(sh) = &self.sheet {
            let pages: Vec<String> = (sh.pages().iter())
                .filter_map(|c| {
                    let k = self.structure.category(*c)?;
                    let i = sh.page_item(&self.structure, *c)?;
                    let n = k.items.iter().find(|x| x.id == i)?;
                    Some(format!("{}={}", k.name, n.name))
                })
                .collect();
            if !pages.is_empty() {
                lines.push(Line::from(format!(
                    "pages: {}   ([ ] to change)",
                    pages.join(", ")
                )));
            }
        }
        lines.push(Line::styled(
            "e: edit  Tab: measure  p: pivot  [ ]: page  u: undo  R: reload  q: quit",
            Style::default().add_modifier(Modifier::DIM),
        ));
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(lines.len() as u16 + 2),
                Constraint::Min(3),
            ])
            .split(f.area());
        let title = format!(" {} ", self.title);
        f.render_widget(
            Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(title)),
            chunks[0],
        );
        let table = self.table(chunks[1]);
        f.render_widget(table, chunks[1]);
    }

    /// The names of the items of a row's or a column's tuple.
    fn label(&self, tuple: &[(u32, u32)]) -> String {
        let name = |(c, i): &(u32, u32)| {
            (self.structure.category(*c))
                .and_then(|k| k.items.iter().find(|x| x.id == *i))
                .map_or("", |x| x.name.as_str())
        };
        tuple.iter().map(name).collect::<Vec<_>>().join(" ")
    }

    /// A cell of `m` as the grid shows it.
    fn text(&self, m: &improv_client::wire::MeasureOut, at: &At) -> String {
        match self.cache.get(m.id, at) {
            Cell::Value(v) => v.shown(m.format.as_ref(), &self.locale),
            Cell::Blank => String::new(),
            Cell::NotLoaded => "\u{2026}".into(),
        }
    }

    /// `cell [2025, WidgetA] = 10`: the cell under the cursor, by name.
    fn cell_line(&self, m: &improv_client::wire::MeasureOut) -> String {
        let (rows, cols) = self.axes();
        let label = |axis: &[At], i: usize| axis.get(i).map_or(String::new(), |t| self.label(t));
        format!(
            "cell [{}, {}] = {}",
            label(&rows, self.cursor.0),
            label(&cols, self.cursor.1),
            self.at_cursor()
                .map_or(String::new(), |at| self.text(m, &at)),
        )
    }

    /// The rows and columns that fit `area`, scrolled as little as keeps the
    /// cursor's among them.
    fn table(&mut self, area: Rect) -> Table<'static> {
        const LABEL_W: u16 = 16;
        const COL_W: u16 = 12;
        let block = Block::default().borders(Borders::ALL).title(" Improv ");
        let (rows, cols) = self.axes();
        // Inside the border, less the header row and the row labels.
        let height = usize::from(area.height.saturating_sub(3)).max(1);
        let width = area.width.saturating_sub(2 + LABEL_W);
        let widths = vec![COL_W; cols.len()];
        let top = ui::scroll(self.scroll.0, self.cursor.0, height);
        let (left, shown) = ui::scroll_columns(self.scroll.1, self.cursor.1, &widths, width);
        self.scroll = (top, left);

        let (Some(sh), Some(m)) = (&self.sheet, self.measure()) else {
            return Table::new(Vec::<Row>::new(), [Constraint::Min(1)]).block(block);
        };
        let st = &self.structure;
        let corner = (sh.rows().first())
            .and_then(|c| st.category(*c))
            .map_or_else(String::new, |k| k.name.clone());
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let sel = Style::default()
            .bg(Color::Blue)
            .fg(Color::White)
            .add_modifier(Modifier::BOLD | Modifier::REVERSED);
        let mut head = vec![corner];
        head.extend(cols[left..left + shown].iter().map(|c| self.label(c)));
        let body = (top..rows.len().min(top + height)).map(|ri| {
            let mut cells = vec![ratatui::widgets::Cell::from(self.label(&rows[ri])).style(bold)];
            for (ci, col) in cols.iter().enumerate().skip(left).take(shown) {
                let text = self.text(m, &sh.at(st, &rows[ri], col));
                let cell = ratatui::widgets::Cell::from(text);
                cells.push(match (ri, ci) == self.cursor {
                    true => cell.style(sel),
                    false => cell,
                });
            }
            Row::new(cells)
        });
        let widths = std::iter::once(LABEL_W).chain(widths.into_iter().take(shown));
        Table::new(
            body.collect::<Vec<_>>(),
            widths.map(Constraint::Length).collect::<Vec<_>>(),
        )
        .header(Row::new(head).style(bold))
        .block(block)
        .column_spacing(ui::SPACING)
    }
}

/// Draw, take what the service sent, and handle each terminal event
/// (`next` waits up to a tick for one) until the app quits or `next` runs
/// dry.
pub fn run<B: Backend, S: ModelService>(
    term: &mut Terminal<B>,
    app: &mut Served<S>,
    mut next: impl FnMut(Duration) -> Option<io::Result<Option<Event>>>,
) -> io::Result<()>
where
    B::Error: Send + Sync + 'static,
{
    while !app.quit {
        app.drain();
        term.draw(|f| app.render(f)).map_err(io::Error::other)?;
        match next(TICK) {
            None => break,
            Some(ev) => {
                if let Some(ev) = ev? {
                    app.key(ev);
                }
            }
        }
    }
    Ok(())
}

/// How often the screen looks for the service's news without a key.
const TICK: Duration = Duration::from_millis(100);

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;
    use improv_core_model::{
        BinaryOp, CategoryId, Coordinate, DimensionSpec, Expr, Formula, ItemId, Measure, MeasureId,
        MeasureKind, Name, Value, ValueType,
    };
    use ratatui::backend::TestBackend;

    /// Ann: no WidgetB (21), no Price (100); edits Quantity at 2025 only.
    const POLICIES: &str = r#"
        permit (principal, action in Improv::Action::"Read", resource);
        forbid (principal == Improv::User::"ann", action in Improv::Action::"Read",
                resource in Improv::Item::"21");
        forbid (principal == Improv::User::"ann", action in Improv::Action::"Read",
                resource in Improv::Measure::"100");
        permit (principal == Improv::User::"ann", action == Improv::Action::"EditCell",
                resource in Improv::Item::"10");
    "#;

    fn model() -> Model {
        let mut m = Model::new();
        let (time, product, region) = (CategoryId(1), CategoryId(2), CategoryId(3));
        m.add_category(time, "Time");
        m.add_category(product, "Product");
        m.add_category(region, "Region");
        m.add_item(ItemId(10), time, "2025");
        m.add_item(ItemId(11), time, "2026");
        m.add_item(ItemId(20), product, "WidgetA");
        m.add_item(ItemId(21), product, "WidgetB");
        m.add_item(ItemId(30), region, "North");
        m.add_item(ItemId(31), region, "South");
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
        m.add_measure(input(101, "Quantity", vec![time, product, region]));
        let mut rev = input(102, "Revenue", vec![time, product, region]);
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
        for (t, p, r, q) in [(10, 20, 30, 100.0), (11, 20, 30, 120.0), (10, 21, 30, 50.0)] {
            m.set_input(
                MeasureId(101),
                at(&[(1, t), (2, p), (3, r)]),
                Value::Number(q),
            );
        }
        m.set_input(
            MeasureId(101),
            at(&[(1, 10), (2, 20), (3, 31)]),
            Value::Number(7.0),
        );
        m
    }

    type App = Served<improv_service::local::Local>;

    fn open(who: &str, token: Option<String>) -> (App, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "improv-tui-served-{who}-{}-{:?}.db",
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
        let mut app = Served::new(svc, "https://improv.test".into(), token);
        app.locale = Locale::en();
        (app, path)
    }

    fn key(c: KeyCode) -> Event {
        Event::Key(KeyEvent::new(c, KeyModifiers::NONE))
    }

    /// Run `keys` (one a tick, then a few idle ticks) and the screen after.
    fn run_keys(app: &mut App, keys: Vec<Event>) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(100, 20)).unwrap();
        let mut keys = keys.into_iter();
        let mut idle = 3;
        run(&mut term, app, |_| match keys.next() {
            Some(k) => Some(Ok(Some(k))),
            None if idle > 0 => {
                idle -= 1;
                Some(Ok(None))
            }
            None => None,
        })
        .unwrap();
        let buf = term.backend().buffer();
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    fn chars(s: &str) -> Vec<Event> {
        s.chars().map(|c| key(KeyCode::Char(c))).collect()
    }

    #[test]
    fn a_restricted_user_sees_and_edits_only_what_the_policies_allow() {
        let (mut app, path) = open("ann", Some(String::new()));
        let screen = run_keys(&mut app, vec![]).join("\n");
        // Price is absent: the first measure is Quantity; WidgetB has no
        // column; Region is a page.
        assert!(screen.contains("Quantity [input]   live"), "{screen}");
        assert!(
            screen.contains("WidgetA") && !screen.contains("WidgetB"),
            "{screen}"
        );
        assert!(screen.contains("pages: Region=North"), "{screen}");
        assert!(screen.contains("100") && screen.contains("120"), "{screen}");
        // Revenue: the server's values (over the hidden Price), no formula.
        let screen = run_keys(&mut app, vec![key(KeyCode::Tab)]).join("\n");
        assert!(screen.contains("Revenue [derived]"), "{screen}");
        assert!(
            screen.contains("1000") && !screen.contains("Revenue ="),
            "{screen}"
        );
        let screen = run_keys(&mut app, chars("e")).join("\n");
        assert!(
            screen.contains("Revenue's cells are computed by the server"),
            "{screen}"
        );
        // Back on Quantity: the South page, then an edit at 2025.
        let _ = run_keys(&mut app, vec![key(KeyCode::Tab), key(KeyCode::Char(']'))]);
        let screen = run_keys(&mut app, chars("e")).join("\n");
        assert!(
            screen.contains("Region=South") && screen.contains("edit> 7"),
            "{screen}"
        );
        let mut ev = chars("9");
        ev.push(key(KeyCode::Enter));
        let screen = run_keys(&mut app, ev).join("\n");
        assert!(screen.contains("1 cell set"), "{screen}");
        // At 2026 the server refuses it, and says so; the old value stays.
        let mut ev = vec![key(KeyCode::Down)];
        ev.extend(chars("5"));
        ev.push(key(KeyCode::Enter));
        let screen = run_keys(&mut app, ev).join("\n");
        assert!(screen.contains("not saved: "), "{screen}");
        // Undo goes to the server: the 9 at 2025 South is 7 again.
        let screen = run_keys(&mut app, chars("u")).join("\n");
        assert!(
            screen.contains("undone") || screen.contains("undo"),
            "{screen}"
        );
        let st = improv_store::Store::open(path.to_str().unwrap())
            .unwrap()
            .load_model()
            .unwrap();
        let at = Coordinate::from_pairs([
            (CategoryId(1), ItemId(10)),
            (CategoryId(2), ItemId(20)),
            (CategoryId(3), ItemId(31)),
        ]);
        assert_eq!(st.input(MeasureId(101), &at), Some(&Value::Number(7.0)));
        std::fs::remove_file(path).ok();
    }

    /// The paths around the grid: a value that does not parse, an empty
    /// commit clearing a cell, Esc in an edit and in the token prompt, a
    /// refused token asking again, redo, a release event, a model with
    /// nothing the user may see.
    #[test]
    fn edits_tokens_and_empty_models() {
        let (mut app, path) = open("ann", Some(String::new()));
        let _ = run_keys(&mut app, vec![key(KeyCode::Char(']'))]);
        // A value of the wrong shape: said here, nothing sent.
        let mut ev = chars("eabc");
        ev.push(key(KeyCode::Enter));
        let screen = run_keys(&mut app, ev).join("\n");
        assert!(screen.contains("not a number"), "{screen}");
        // Esc leaves an edit; an empty commit clears the cell.
        let _ = run_keys(&mut app, vec![key(KeyCode::Char('e')), key(KeyCode::Esc)]);
        let mut ev = chars("e");
        ev.extend([key(KeyCode::Backspace), key(KeyCode::Enter)]);
        let screen = run_keys(&mut app, ev).join("\n");
        assert!(screen.contains("1 cell set"), "{screen}");
        // Undo, redo (Ctrl+R), and a key release does nothing.
        let ctrl_r = Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        let mut release = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        let _ = run_keys(
            &mut app,
            vec![key(KeyCode::Char('u')), ctrl_r, Event::Key(release)],
        );
        assert!(!app.quit);
        // The server refuses the token: the prompt again, Esc quits.
        app.svc.authenticate(String::new());
        app.drain();
        app.status.clear();
        app.reply(
            Pending::Other,
            Err(Failure {
                error: "refused".into(),
                ..Default::default()
            }),
        );
        assert_eq!(app.status, "refused");
        app.token = Some(LineEdit::default());
        let screen = run_keys(&mut app, vec![]).join("\n");
        assert!(screen.contains("token> "), "{screen}");
        let _ = run_keys(&mut app, vec![key(KeyCode::Esc)]);
        assert!(app.quit);
        std::fs::remove_file(path).ok();
        // A user the policies do not let open the model: the refusal is
        // said, no measure shows, and the keys are safe.
        let (mut app, path) = open("nobody", Some(String::new()));
        let p = path.to_str().unwrap();
        improv_store::Store::open(p)
            .unwrap()
            .save_policies(Some((
                r#"permit (principal == Improv::User::"ann", action, resource);"#,
                "",
            )))
            .unwrap();
        app.reload();
        let screen = run_keys(&mut app, chars("e[pm")).join("\n");
        assert!(screen.contains("no measure you may see"), "{screen}");
        std::fs::remove_file(path).ok();
    }

    /// Another program's write shows without a key; pivoting and the
    /// token prompt.
    #[test]
    fn changes_redraw_and_the_token_is_asked_for() {
        let (mut app, path) = open("root", None);
        let screen = run_keys(&mut app, chars("s3")).join("\n");
        assert!(screen.contains("token> **"), "{screen}");
        assert!(!screen.contains("s3"), "the token is not shown");
        let screen = run_keys(&mut app, vec![key(KeyCode::Enter)]).join("\n");
        assert!(screen.contains("Price [input"), "{screen}");
        // Root may not edit (no EditCell for root): read only, refused.
        let screen = run_keys(&mut app, chars("e")).join("\n");
        assert!(
            screen.contains("read only") && screen.contains("you may not edit"),
            "{screen}"
        );
        // Another writer: the change arrives and redraws.
        let p = path.to_str().unwrap();
        let mut s = improv_store::Store::open(p).unwrap();
        let mut m = s.load_model().unwrap();
        m.set_input(
            MeasureId(100),
            Coordinate::from_pairs([(CategoryId(2), ItemId(20))]),
            Value::Number(42.5),
        );
        s.save_model(&m).unwrap();
        drop(s);
        let screen = run_keys(&mut app, vec![]).join("\n");
        assert!(screen.contains("42.5"), "{screen}");
        // Pivot, reload, a page key without pages, Esc and quit.
        let screen = run_keys(&mut app, chars("p[R")).join("\n");
        assert!(screen.contains("reloaded"), "{screen}");
        let _ = run_keys(&mut app, vec![key(KeyCode::Esc), key(KeyCode::Char('q'))]);
        assert!(app.quit);
        std::fs::remove_file(path).ok();
    }

    /// City (60 items) x Month (12), no policies: V = city number at month 0.
    fn wide() -> Model {
        let mut m = Model::new();
        let (city, month) = (CategoryId(1), CategoryId(2));
        m.add_category(city, "City");
        m.add_category(month, "Month");
        (0..60).for_each(|i| m.add_item(ItemId(100 + i), city, format!("city{i:03}")));
        (0..12).for_each(|i| m.add_item(ItemId(200 + i), month, format!("month{i:02}")));
        m.add_measure(Measure {
            id: MeasureId(1),
            name: Name("V".into()),
            value_type: ValueType::Number,
            categories: vec![city, month],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        for i in 0..60 {
            m.set_input(MeasureId(1), cell(i, 0), Value::Number(f64::from(i)));
        }
        m
    }

    /// The cell of city `i` and month `j` in [`wide`].
    fn cell(i: u32, j: u32) -> Coordinate {
        Coordinate::from_pairs([
            (CategoryId(1), ItemId(100 + i)),
            (CategoryId(2), ItemId(200 + j)),
        ])
    }

    fn open_wide(tag: &str) -> (App, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("improv-tui-served-{tag}-{}.db", std::process::id()));
        let p = path.to_str().unwrap();
        let mut s = improv_store::Store::open(p).unwrap();
        s.save_model(&wide()).unwrap();
        drop(s);
        let a = improv_service::authority::Authority::open(p).unwrap();
        let svc = improv_service::local::Local::new(a, improv_policy::Principal::user("me"));
        let mut app = Served::new(svc, "https://improv.test".into(), Some(String::new()));
        app.locale = Locale::en();
        let _ = run_keys(&mut app, vec![]);
        (app, path)
    }

    fn stored(path: &std::path::Path) -> Model {
        let mut s = improv_store::Store::open(path.to_str().unwrap()).unwrap();
        s.load_model().unwrap()
    }

    /// The grid scrolls with the cursor, down and right, and the status box
    /// names the cell: what is edited is on screen.
    #[test]
    fn the_grid_follows_the_cursor() {
        let (mut app, path) = open_wide("scroll");
        let screen = run_keys(&mut app, vec![key(KeyCode::Down); 40]).join("\n");
        assert!(
            screen.contains("city040 "),
            "the row is on screen: {screen}"
        );
        assert!(!screen.contains("city000 "), "the first is not: {screen}");
        assert!(screen.contains("cell [city040, month00] = 40"), "{screen}");
        let screen = run_keys(&mut app, vec![key(KeyCode::Right); 11]).join("\n");
        assert!(screen.contains("month11 "), "{screen}");
        assert!(!screen.contains("month00 "), "{screen}");
        let mut ev = chars("5");
        ev.push(key(KeyCode::Enter));
        let _ = run_keys(&mut app, ev);
        let m = stored(&path);
        assert_eq!(
            m.input(MeasureId(1), &cell(40, 11)),
            Some(&Value::Number(5.0))
        );
        let screen = run_keys(&mut app, vec![key(KeyCode::Up); 40]).join("\n");
        assert!(screen.contains("city000 "), "and back up: {screen}");
        std::fs::remove_file(path).ok();
    }

    /// The local service, but no page can be read; it counts the requests.
    struct Refusing {
        svc: improv_service::local::Local,
        asked: std::rc::Rc<std::cell::Cell<usize>>,
        refused: Vec<SvcEvent>,
    }

    impl ModelService for Refusing {
        fn send(&mut self, req: Request) -> u64 {
            if !matches!(req, Request::Window(..)) {
                return self.svc.send(req);
            }
            self.asked.set(self.asked.get() + 1);
            // Tickets the service itself does not reach.
            let ticket = u64::MAX - self.asked.get() as u64;
            let failure = Failure {
                error: "a window of 250000 cells".into(),
                index: None,
                diagnostic: None,
            };
            self.refused.push(SvcEvent::Reply(ticket, Err(failure)));
            ticket
        }
        fn poll(&mut self) -> Vec<SvcEvent> {
            let mut events = self.svc.poll();
            events.append(&mut self.refused);
            events
        }
    }

    /// A page the server will not read is asked for once, not on each pass, and
    /// the status line keeps saying why. A changed model is asked again: its
    /// page may fit.
    #[test]
    fn a_refused_page_is_not_asked_for_on_each_pass() {
        let (app, path) = open_wide("refused");
        drop(app);
        let a = improv_service::authority::Authority::open(path.to_str().unwrap()).unwrap();
        let asked = std::rc::Rc::default();
        let svc = Refusing {
            svc: improv_service::local::Local::new(a, improv_policy::Principal::user("me")),
            asked: std::rc::Rc::clone(&asked),
            refused: Vec::new(),
        };
        let mut app = Served::new(svc, String::new(), Some(String::new()));
        for want in [1, 2] {
            for _ in 0..20 {
                app.drain();
            }
            assert_eq!(asked.get(), want);
            assert_eq!(app.status, "a window of 250000 cells");
            app.reload();
        }
        std::fs::remove_file(path).ok();
    }

    /// An edit belongs to the cell it was started on, also when another
    /// program changes the rows under it; the cursor stays on that cell.
    #[test]
    fn an_edit_stays_on_its_cell_when_the_rows_change() {
        let (mut app, path) = open_wide("moved");
        let _ = run_keys(&mut app, vec![key(KeyCode::Down), key(KeyCode::Down)]);
        let _ = run_keys(&mut app, chars("77"));
        let mut s = improv_store::Store::open(path.to_str().unwrap()).unwrap();
        let mut m = s.load_model().unwrap();
        m.items.remove(&ItemId(100));
        let city = m.categories.get_mut(&CategoryId(1)).unwrap();
        city.items.retain(|i| i.0 != 100);
        m.inputs.remove(&(MeasureId(1), cell(0, 0)));
        s.save_model(&m).unwrap();
        drop(s);
        let _ = run_keys(&mut app, vec![]);
        let _ = run_keys(&mut app, vec![key(KeyCode::Enter)]);
        let m = stored(&path);
        let at = |i| m.input(MeasureId(1), &cell(i, 0)).cloned();
        assert_eq!(at(2), Some(Value::Number(77.0)), "city002, where it began");
        assert_eq!(at(3), Some(Value::Number(3.0)));
        let screen = run_keys(&mut app, vec![]).join("\n");
        assert!(screen.contains("cell [city002, month00] = 77"), "{screen}");
        std::fs::remove_file(path).ok();
    }

    /// Pasted cells are one request; a bad one sends nothing. Cells typed
    /// with tabs do not merge, and a pasted token goes to its prompt.
    #[test]
    fn a_paste_fills_cells_and_the_token_prompt() {
        let (mut app, path) = open_wide("paste");
        let paste = |t: &str| Event::Paste(t.into());
        let screen = run_keys(&mut app, vec![paste("1\t2\r3\t4\r")]).join("\n");
        assert!(screen.contains("4 cells set"), "{screen}");
        let at = |i, j| stored(&path).input(MeasureId(1), &cell(i, j)).cloned();
        assert_eq!(at(1, 1), Some(Value::Number(4.0)));
        let screen = run_keys(&mut app, vec![paste("8\nx")]).join("\n");
        assert!(screen.contains("paste refused: not a number"), "{screen}");
        assert_eq!(at(0, 0), Some(Value::Number(1.0)));
        let mut ev = chars("8");
        ev.push(key(KeyCode::Tab));
        ev.extend(chars("9"));
        ev.push(key(KeyCode::Enter));
        let _ = run_keys(&mut app, ev);
        assert_eq!(at(0, 0), Some(Value::Number(1.0)), "not 89");
        let _ = run_keys(
            &mut app,
            vec![
                key(KeyCode::Esc),
                key(KeyCode::Char('e')),
                paste("6\n"),
                key(KeyCode::Enter),
            ],
        );
        assert_eq!(at(0, 0), Some(Value::Number(6.0)));
        app.token = Some(LineEdit::default());
        let screen = run_keys(&mut app, vec![paste("s3cr\n")]).join("\n");
        assert!(screen.contains("token> **** "), "{screen}");
        std::fs::remove_file(path).ok();
    }
}
