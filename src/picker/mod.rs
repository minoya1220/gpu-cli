//! Keyboard picker: one loop hosting a stack of screens.
//!
//! Moving between screens never leaves the loop, so a transition costs one
//! redraw and no keypress can fall between two terminal sessions. Slow work
//! (GitHub CLI and Vast API calls) runs in `Job`s off the loop, so every key,
//! including ` (back) and Ctrl-C, is handled immediately even while a screen
//! is still loading. The engine here does no I/O; `term` drives it.

pub mod job;
pub mod keys;
pub mod term;
#[cfg(test)]
pub mod testing;

use std::cell::RefCell;
use std::rc::{Rc, Weak};

#[cfg(test)]
pub use job::JobObserver;
pub use job::{AnyJob, Job, JobState};
use keys::Key;

use crate::ctx::Ctx;
use crate::error::{Error, Result};
use crate::pyfmt::{casefold, is_printable, is_printable_str};

/// A choice on a screen: the value it selects and its label.
#[derive(Clone, Debug, PartialEq)]
pub struct Opt<V> {
    pub value: V,
    pub label: String,
    /// Explicit digit on unfiltered menus; otherwise numbering is positional.
    pub digit: Option<u8>,
}

impl<V> Opt<V> {
    pub fn new(value: V, label: impl Into<String>) -> Opt<V> {
        Opt {
            value,
            label: label.into(),
            digit: None,
        }
    }

    pub fn digit(mut self, digit: u8) -> Self {
        self.digit = Some(digit);
        self
    }
}

/// Option values of one flow; text entry screens submit their text.
pub trait PickValue: Clone + 'static {
    fn from_text(text: String) -> Self;
}

impl PickValue for String {
    fn from_text(text: String) -> Self {
        text
    }
}

/// What selecting leads to: a screen, an inline notice, or the flow's result.
#[allow(clippy::large_enum_variant)] // Built once per key press; boxing buys nothing.
pub enum Next<V, R> {
    Screen(Screen<V, R>),
    /// Keep the current screen and show an actionable message until dismissed.
    Notice(String),
    Done(R),
}

type Options<V> = Box<dyn Fn() -> Vec<Opt<V>>>;
type SearchOptions<V> = Box<dyn Fn(&str) -> Vec<Opt<V>>>;
/// Checks text entry; the error is shown inline.
pub type Validate = Box<dyn Fn(&str) -> std::result::Result<(), String>>;
type Settled<V, R> = Box<dyn Fn() -> Option<Next<V, R>>>;

/// One step of a picker flow.
///
/// `options` is called on every redraw, so labels can reflect data that loads
/// later. `select` returns the next screen, or the flow's final result.
type SelectionNote<V> = Box<dyn Fn(&V) -> String>;

pub struct Screen<V, R> {
    pub title: String,
    pub title_source: Option<Box<dyn Fn() -> String>>,
    pub options: Options<V>,
    pub select: Box<dyn Fn(V) -> Next<V, R>>,
    /// Options searched instead of `options` while a filter is typed.
    pub search: Option<SearchOptions<V>>,
    /// Must finish before options are shown; starts when the screen first opens.
    pub load: Option<Box<dyn AnyJob>>,
    pub loading: String,
    pub empty: String,
    /// Starts on open, never blocks choices. Results update labels on redraw.
    pub background: Vec<Rc<dyn AnyJob>>,
    pub selection_note: Option<SelectionNote<V>>,
    /// Digits choose directly on unfiltered lists with explicit digits or at most nine rows.
    pub quick_select: bool,
    /// Optional background load: static choices remain usable while it runs or fails.
    pub load_required: bool,
    /// Text entry shares the same loop and stack; validation gives an inline error.
    pub text_input: bool,
    pub submit_on_right: bool,
    pub input_label: String,
    pub input_hint: String,
    pub back_clears_input: bool,
    pub validate: Option<Validate>,
    pub on_settled: Option<Settled<V, R>>,
    pub settle_active_only: bool,
    pub notice: String,
    pub wait_initial: bool,
    pub initial_cursor: Option<Box<dyn Fn() -> usize>>,
}

impl<V: PickValue, R: 'static> Screen<V, R> {
    pub fn new(
        title: impl Into<String>,
        options: impl Fn() -> Vec<Opt<V>> + 'static,
        select: impl Fn(V) -> Next<V, R> + 'static,
    ) -> Screen<V, R> {
        Screen {
            title: title.into(),
            title_source: None,
            options: Box::new(options),
            select: Box::new(select),
            search: None,
            load: None,
            loading: "Loading...".into(),
            empty: "Nothing to choose from".into(),
            background: Vec::new(),
            selection_note: None,
            quick_select: true,
            load_required: true,
            text_input: false,
            submit_on_right: true,
            input_label: "Input".into(),
            input_hint: String::new(),
            back_clears_input: true,
            validate: None,
            on_settled: None,
            settle_active_only: false,
            notice: String::new(),
            wait_initial: false,
            initial_cursor: None,
        }
    }

    pub fn search(mut self, search: impl Fn() -> Vec<Opt<V>> + 'static) -> Self {
        self.search = Some(Box::new(move |_| search()));
        self
    }

    /// Query-aware discovery without expanding all variants for a broad filter.
    pub fn search_filtered(mut self, search: impl Fn(&str) -> Vec<Opt<V>> + 'static) -> Self {
        self.search = Some(Box::new(search));
        self
    }

    /// Adapt a nested flow without ending the current loop or losing its stack.
    pub(crate) fn remap<W: PickValue, S: 'static>(
        self,
        wrap: Rc<dyn Fn(V) -> W>,
        unwrap: Rc<dyn Fn(W) -> V>,
        done: Rc<dyn Fn(R) -> Next<W, S>>,
    ) -> Screen<W, S> {
        let options = self.options;
        let output = wrap.clone();
        let select = self.select;
        let w = wrap.clone();
        let u = unwrap.clone();
        let d = done.clone();
        let search = self.search.map(|source| {
            let w = wrap.clone();
            Box::new(move |q: &str| map_options(source(q), &w)) as SearchOptions<W>
        });
        let note = self.selection_note.map(|note| {
            let u = unwrap.clone();
            Box::new(move |value: &W| note(&u(value.clone()))) as SelectionNote<W>
        });
        let settled = self.on_settled.map(|callback| {
            let w = wrap.clone();
            let u = unwrap.clone();
            let d = done.clone();
            Box::new(move || callback().map(|n| map_next(n, w.clone(), u.clone(), d.clone())))
                as Settled<W, S>
        });
        Screen {
            title: self.title,
            title_source: self.title_source,
            options: Box::new(move || map_options(options(), &output)),
            select: Box::new(move |v| map_next(select(u(v)), w.clone(), unwrap.clone(), d.clone())),
            search,
            selection_note: note,
            on_settled: settled,
            settle_active_only: self.settle_active_only,
            load: self.load,
            loading: self.loading,
            empty: self.empty,
            background: self.background,
            quick_select: self.quick_select,
            load_required: self.load_required,
            text_input: self.text_input,
            submit_on_right: self.submit_on_right,
            input_label: self.input_label,
            input_hint: self.input_hint,
            back_clears_input: self.back_clears_input,
            validate: self.validate,
            notice: self.notice,
            wait_initial: self.wait_initial,
            initial_cursor: self.initial_cursor,
        }
    }

    pub fn load(mut self, job: impl AnyJob + 'static) -> Self {
        self.load = Some(Box::new(job));
        self
    }

    pub fn loading(mut self, text: impl Into<String>) -> Self {
        self.loading = text.into();
        self
    }

    pub fn empty(mut self, text: impl Into<String>) -> Self {
        self.empty = text.into();
        self
    }

    pub fn background(mut self, job: impl AnyJob + 'static) -> Self {
        self.background.push(Rc::new(job));
        self
    }
    pub fn prices(self, job: impl AnyJob + 'static) -> Self {
        self.background(job)
    }
    pub fn selection_note(mut self, note: impl Fn(&V) -> String + 'static) -> Self {
        self.selection_note = Some(Box::new(note));
        self
    }

    pub fn quick_select(mut self, on: bool) -> Self {
        self.quick_select = on;
        self
    }

    pub fn load_required(mut self, on: bool) -> Self {
        self.load_required = on;
        self
    }

    pub fn text_input(mut self, validate: Option<Validate>) -> Self {
        self.text_input = true;
        self.validate = validate;
        self
    }

    pub(crate) fn title_with(mut self, title: impl Fn() -> String + 'static) -> Self {
        self.title_source = Some(Box::new(title));
        self
    }

    pub(crate) fn submit_on_right(mut self, on: bool) -> Self {
        self.submit_on_right = on;
        self
    }

    pub fn input_hint(mut self, hint: impl Into<String>) -> Self {
        self.input_hint = hint.into();
        self
    }

    pub fn back_clears_input(mut self, on: bool) -> Self {
        self.back_clears_input = on;
        self
    }

    pub fn input_label(mut self, label: impl Into<String>) -> Self {
        self.input_label = label.into();
        self
    }

    pub fn on_settled(mut self, f: impl Fn() -> Option<Next<V, R>> + 'static) -> Self {
        self.on_settled = Some(Box::new(f));
        self
    }

    /// Approval continuations must not complete after Back removed their page.
    /// Repository invalidation intentionally retains its global callback policy.
    pub(crate) fn settle_active_only(mut self) -> Self {
        self.settle_active_only = true;
        self
    }

    pub fn notice(mut self, text: impl Into<String>) -> Self {
        self.notice = text.into();
        self
    }

    pub fn highlight(mut self, cursor: impl Fn() -> usize + 'static) -> Self {
        self.initial_cursor = Some(Box::new(cursor));
        self
    }

    pub fn wait_initial(mut self, on: bool) -> Self {
        self.wait_initial = on;
        self
    }
}

fn map_options<V, W>(options: Vec<Opt<V>>, wrap: &Rc<dyn Fn(V) -> W>) -> Vec<Opt<W>> {
    options
        .into_iter()
        .map(|o| Opt {
            value: wrap(o.value),
            label: o.label,
            digit: o.digit,
        })
        .collect()
}
pub(crate) fn map_next<V: PickValue, R: 'static, W: PickValue, S: 'static>(
    next: Next<V, R>,
    wrap: Rc<dyn Fn(V) -> W>,
    unwrap: Rc<dyn Fn(W) -> V>,
    done: Rc<dyn Fn(R) -> Next<W, S>>,
) -> Next<W, S> {
    match next {
        Next::Screen(s) => Next::Screen(s.remap(wrap, unwrap, done)),
        Next::Notice(m) => Next::Notice(m),
        Next::Done(r) => done(r),
    }
}

/// Append a flow without ending its loop or discarding its navigation stack.
pub(crate) fn then<V: PickValue, R: 'static, S: 'static>(
    step: Next<V, R>,
    done: impl Fn(R) -> Next<V, S> + 'static,
) -> Next<V, S> {
    map_next(step, Rc::new(|v| v), Rc::new(|v| v), Rc::new(done))
}

/// Resolve `step` with `below` already on the navigation stack beneath it,
/// so back leaves the step for those screens, the topmost first.
pub(crate) fn resolve_under<V: PickValue, R: 'static>(
    ctx: &Ctx,
    mut below: Vec<Screen<V, R>>,
    step: Next<V, R>,
) -> Result<R> {
    match step {
        Next::Screen(screen) => {
            below.push(screen);
            pick_path(ctx, below)
        }
        step => resolve(ctx, step),
    }
}

pub(crate) fn resolve<V: PickValue, R: 'static>(ctx: &Ctx, step: Next<V, R>) -> Result<R> {
    match step {
        Next::Screen(screen) => pick(ctx, screen),
        Next::Notice(message) => Err(Error::msg(message)),
        Next::Done(done) => Ok(done),
    }
}

/// A screen on the navigation stack with its filter and cursor.
struct View<V, R> {
    screen: Rc<Screen<V, R>>,
    filter: String,
    cursor: usize,
    moved: bool,
    error: String,
    selection_notice: Option<String>,
}

impl<V: PickValue, R: 'static> View<V, R> {
    fn new(screen: Screen<V, R>) -> View<V, R> {
        View {
            screen: Rc::new(screen),
            filter: String::new(),
            cursor: 0,
            moved: false,
            error: String::new(),
            selection_notice: None,
        }
    }

    fn ready(&self) -> bool {
        let load = self.screen.load.as_deref();
        if self.screen.wait_initial
            && load.is_some_and(|l| matches!(l.state(), JobState::Idle | JobState::Running))
        {
            return false;
        }
        !self.screen.load_required || load.is_none_or(|l| l.state() == JobState::Done)
    }

    fn entries(&self) -> Vec<Opt<V>> {
        if !self.ready() {
            return Vec::new();
        }
        let source = match &self.screen.search {
            Some(search) if !self.filter.is_empty() => search(&self.filter),
            _ => (self.screen.options)(),
        };
        let needle = casefold(&self.filter);
        source
            .into_iter()
            .filter(|o| casefold(&o.label).contains(&needle))
            .collect()
    }

    fn current(&self, count: usize) -> usize {
        let cursor = if !self.moved && self.filter.is_empty() {
            self.screen
                .initial_cursor
                .as_ref()
                .map(|f| f())
                .unwrap_or(self.cursor)
        } else {
            self.cursor
        };
        cursor.min(count.saturating_sub(1))
    }

    fn quick_select(&self, entries: &[Opt<V>]) -> bool {
        self.screen.quick_select
            && self.filter.is_empty()
            && (entries.iter().any(|o| o.digit.is_some()) || (1..=9).contains(&entries.len()))
    }

    fn load_failed_required(&self) -> bool {
        self.screen.load_required
            && self
                .screen
                .load
                .as_deref()
                .is_some_and(|l| l.state() == JobState::Failed)
    }

    fn set_filter(&mut self, filter: String) {
        self.filter = filter;
        self.cursor = 0;
        self.moved = true;
        self.error.clear();
    }
}

/// How a picker ended.
#[derive(Debug, PartialEq)]
pub enum Outcome<R> {
    Done(R),
    Cancelled(i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Plain,
    Title,
    Filter,
    Selected,
    Note,
    Error,
}

/// One logical line of styled text.
pub type Line = Vec<(Style, String)>;

/// Body lines wrap. Long typed-prompt titles also wrap so paid quotes cannot
/// lose their price/deadline on narrow terminals; other header lines are cut.
pub struct Frame {
    pub header: Vec<Line>,
    pub wrap_title: bool,
    pub body: Vec<Line>,
    /// The body line holding the selection, kept visible when scrolling.
    pub cursor_line: Option<usize>,
    pub footer: String,
}

/// The visible state, published for tests after every redraw.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub title: String,
    pub filter: String,
    pub labels: Vec<String>,
    pub footer: String,
    pub notice: String,
    pub loading: String,
    pub body: Vec<String>,
    pub done: bool,
    /// Set once the loop has drawn its first frame.
    pub drawn: bool,
}

/// The picker state machine: a stack of views, driven by keys and job
/// completions.
pub struct Core<V, R> {
    stack: Vec<View<V, R>>,
    quit_pending: bool,
    outcome: Option<Outcome<R>>,
    this: Weak<RefCell<Core<V, R>>>,
}

impl<V: PickValue, R: 'static> Core<V, R> {
    /// A picker on `path`, a navigation stack listed bottom first. Each
    /// screen opens in turn, as if the user had chosen their way to the top.
    pub fn new(path: Vec<Screen<V, R>>) -> Rc<RefCell<Core<V, R>>> {
        assert!(!path.is_empty(), "picker stack is never empty");
        let core = Rc::new(RefCell::new(Core {
            stack: Vec::new(),
            quit_pending: false,
            outcome: None,
            this: Weak::new(),
        }));
        let mut state = core.borrow_mut();
        state.this = Rc::downgrade(&core);
        for screen in path {
            state.stack.push(View::new(screen));
            state.open(false);
        }
        drop(state);
        core
    }

    fn view(&self) -> &View<V, R> {
        self.stack.last().expect("picker stack is never empty")
    }

    fn view_mut(&mut self) -> &mut View<V, R> {
        self.stack.last_mut().expect("picker stack is never empty")
    }

    pub fn finished(&self) -> bool {
        self.outcome.is_some()
    }

    /// Nothing left to wait for: finished, or the current screen's load ended.
    pub fn idle(&self) -> bool {
        self.finished()
            || self
                .view()
                .screen
                .load
                .as_deref()
                .is_none_or(|l| !matches!(l.state(), JobState::Idle | JobState::Running))
    }

    pub fn take_outcome(&mut self) -> Option<Outcome<R>> {
        self.outcome.take()
    }

    fn exit(&mut self, outcome: Outcome<R>) {
        if self.outcome.is_none() {
            self.outcome = Some(outcome);
        }
    }

    /// Start the top screen's load (`retry` restarts a failed one).
    pub fn open(&mut self, retry: bool) {
        let screen = self.view().screen.clone();
        for job in &screen.background {
            if job.state() == JobState::Idle || (retry && job.state() == JobState::Failed) {
                job.start(Box::new(|| {}));
            }
        }
        let Some(load) = screen.load.as_deref() else {
            return;
        };
        if retry || matches!(load.state(), JobState::Idle | JobState::Running) {
            let this = self.this.clone();
            let settled_screen = screen.clone();
            load.start(Box::new(move || {
                if let Some(core) = this.upgrade() {
                    Core::settled(&core, &settled_screen);
                }
            }));
        }
    }

    fn settled(core: &Rc<RefCell<Core<V, R>>>, screen: &Rc<Screen<V, R>>) {
        if screen.settle_active_only {
            let state = core.borrow();
            if state.finished() || !Rc::ptr_eq(&state.view().screen, screen) {
                return;
            }
        }
        let Some(on_settled) = &screen.on_settled else {
            return;
        };
        match on_settled() {
            Some(Next::Screen(replacement)) => {
                let mut core = core.borrow_mut();
                core.stack = vec![View::new(replacement)];
                core.open(false);
            }
            Some(Next::Notice(message)) => {
                core.borrow_mut().view_mut().selection_notice = Some(message)
            }
            Some(Next::Done(result)) => core.borrow_mut().exit(Outcome::Done(result)),
            None => {}
        }
    }

    fn choose(&mut self, value: V) {
        let following = (self.view().screen.select)(value);
        match following {
            Next::Screen(screen) => {
                self.stack.push(View::new(screen));
                self.open(false);
            }
            Next::Notice(message) => self.view_mut().selection_notice = Some(message),
            Next::Done(result) => self.exit(Outcome::Done(result)),
        }
    }

    fn move_cursor(&mut self, delta: isize) {
        let count = self.view().entries().len();
        if count > 0 {
            let view = self.view_mut();
            let current = view.current(count) as isize;
            view.cursor = (current + delta).rem_euclid(count as isize) as usize;
            view.moved = true;
        }
    }

    pub fn handle_key(&mut self, key: Key) {
        if self.outcome.is_some() {
            return;
        }
        // A selection notice is modal: don't change hidden choices or let
        // buffered selection presses dismiss setup instructions before they are read.
        if self.view().selection_notice.is_some()
            && !matches!(key, Key::Left | Key::CtrlC | Key::CtrlD)
        {
            return;
        }
        // Any key but a back key disarms the first-screen quit, including ignored keys.
        let back = matches!(key, Key::Left);
        if !back {
            self.quit_pending = false;
        }
        match key {
            Key::Up => self.move_cursor(-1),
            Key::Down => self.move_cursor(1),
            Key::Right if self.view().screen.submit_on_right => self.enter(),
            Key::Enter => self.enter(),
            Key::Left => {
                if self.view().selection_notice.is_some() {
                    self.view_mut().selection_notice = None;
                } else if !self.view().filter.is_empty() && self.view().screen.back_clears_input {
                    self.view_mut().set_filter(String::new());
                } else if self.stack.len() > 1 {
                    self.stack.pop();
                } else if self.quit_pending {
                    self.exit(Outcome::Cancelled(1));
                } else {
                    self.quit_pending = true;
                }
            }
            Key::Backspace => {
                let mut filter = self.view().filter.clone();
                filter.pop();
                self.view_mut().set_filter(filter);
            }
            Key::CtrlR => self.open(true),
            Key::CtrlC => self.exit(Outcome::Cancelled(130)),
            Key::CtrlD => self.exit(Outcome::Cancelled(1)),
            Key::Paste(text) => {
                let text = text.trim();
                if is_printable_str(text) {
                    let filter = format!("{}{}", self.view().filter, text);
                    self.view_mut().set_filter(filter);
                }
            }
            Key::Right | Key::Char('`') | Key::Escape | Key::Ignored | Key::F2 => {}
            Key::Char(c) => self.type_char(c),
        }
    }

    fn enter(&mut self) {
        let view = self.view();
        if view.load_failed_required() {
            self.open(true);
            return;
        }
        if !view.ready() {
            return;
        }
        if view.screen.text_input {
            if let Some(validate) = &view.screen.validate {
                if let Err(error) = validate(&view.filter) {
                    self.view_mut().error = error;
                    return;
                }
            }
            let text = view.filter.clone();
            self.choose(V::from_text(text));
            return;
        }
        let entries = view.entries();
        if !entries.is_empty() {
            let value = entries[view.current(entries.len())].value.clone();
            self.choose(value);
        }
    }

    fn type_char(&mut self, c: char) {
        if !is_printable(c) {
            return;
        }
        if let Some(digit) = c.to_digit(10) {
            let entries = self.view().entries();
            if self.view().quick_select(&entries) {
                let option = if entries.iter().any(|o| o.digit.is_some()) {
                    entries.iter().find(|o| o.digit == Some(digit as u8))
                } else {
                    digit.checked_sub(1).and_then(|i| entries.get(i as usize))
                };
                if let Some(option) = option {
                    self.choose(option.value.clone());
                    return;
                }
            }
        }
        let filter = format!("{}{c}", self.view().filter);
        self.view_mut().set_filter(filter);
    }

    pub fn title(&self) -> String {
        let screen = &self.view().screen;
        screen
            .title_source
            .as_ref()
            .map(|f| f())
            .unwrap_or_else(|| screen.title.clone())
    }

    pub fn filter(&self) -> String {
        self.view().filter.clone()
    }

    /// Labels currently listed, after filtering.
    pub fn labels(&self) -> Vec<String> {
        self.view().entries().into_iter().map(|o| o.label).collect()
    }

    pub fn header(&self) -> Vec<Line> {
        let view = self.view();
        let mut header = vec![vec![(Style::Title, self.title())]];
        if (view.screen.text_input && view.ready()) || !view.filter.is_empty() {
            let prefix = if view.screen.text_input {
                &view.screen.input_label
            } else {
                "Filter"
            };
            header.push(vec![(Style::Filter, format!("{prefix}: {}", view.filter))]);
        }
        header
    }

    /// Body lines and the line index holding the selection.
    pub fn body(&self) -> (Vec<Line>, Option<usize>) {
        let view = self.view();
        let screen = &view.screen;
        let load = screen.load.as_deref();
        let one = |style: Style, text: String| -> Vec<Line> {
            text.split('\n')
                .map(|l| vec![(style, l.to_string())])
                .collect()
        };
        if let Some(message) = &view.selection_notice {
            return (one(Style::Error, message.clone()), None);
        }
        if view.load_failed_required() {
            let error = load.map(|l| l.error()).unwrap_or_default();
            let lines: Vec<String> = crate::pyfmt::splitlines(&error)
                .iter()
                .map(|line| format!("  {line}"))
                .collect();
            return (one(Style::Error, lines.join("\n")), None);
        }
        if !view.ready() {
            return (one(Style::Note, format!("  {}", screen.loading)), None);
        }
        if screen.text_input {
            return if !view.error.is_empty() {
                (one(Style::Error, view.error.clone()), None)
            } else if screen.input_hint.is_empty() {
                (Vec::new(), None)
            } else {
                (one(Style::Note, format!("  {}", screen.input_hint)), None)
            };
        }
        let entries = view.entries();
        if entries.is_empty() {
            let text =
                if load.is_some_and(|l| matches!(l.state(), JobState::Idle | JobState::Running)) {
                    format!("  {}", screen.loading)
                } else if view.filter.is_empty() {
                    format!("  {}", screen.empty)
                } else {
                    "  No matches".into()
                };
            return (one(Style::Note, text), None);
        }
        let current = view.current(entries.len());
        let width = entries.len().to_string().len();
        let mut lines: Vec<Line> = Vec::new();
        if !screen.notice.is_empty() {
            lines.extend(one(Style::Error, format!("  {}", screen.notice)));
        }
        if let Some(note) = &screen.selection_note {
            let text = note(&entries[current].value);
            if !text.is_empty() {
                lines.extend(one(Style::Note, format!("  {text}")));
            }
        }
        let mut cursor_line = None;
        for (index, option) in entries.iter().enumerate() {
            let number = if view.filter.is_empty() {
                option.digit.map(usize::from).unwrap_or(index + 1)
            } else {
                index + 1
            };
            let number = format!("{number:>width$}");
            let label_lines: Vec<&str> = option.label.split('\n').collect();
            if index == current {
                // Scrolls the list so the selected line stays visible.
                cursor_line = Some(lines.len());
                let first = format!("\u{203a} {number}. {}", label_lines[0]);
                lines.push(vec![(Style::Selected, first)]);
                for rest in &label_lines[1..] {
                    lines.push(vec![(Style::Selected, rest.to_string())]);
                }
            } else {
                lines.push(vec![(
                    Style::Plain,
                    format!("  {number}. {}", label_lines[0]),
                )]);
                for rest in &label_lines[1..] {
                    lines.push(vec![(Style::Plain, rest.to_string())]);
                }
            }
        }
        if let Some(load) = load.filter(|_| !screen.load_required) {
            match load.state() {
                JobState::Running => {
                    lines.extend(one(Style::Note, format!("  {}", screen.loading)))
                }
                JobState::Failed => lines.extend(one(Style::Error, format!("  {}", load.error()))),
                _ => {}
            }
        }
        (lines, cursor_line)
    }

    pub fn footer(&self) -> String {
        let view = self.view();
        if view.screen.text_input {
            return "\u{2190} back".into();
        }
        if view.selection_notice.is_some() {
            return "\u{2190} return to choices  Ctrl-C quit".into();
        }
        let screen = &view.screen;
        let load = screen.load.as_deref();
        let mut hints: Vec<String> = if view.load_failed_required() {
            vec![if screen.submit_on_right {
                "\u{2192} retry"
            } else {
                "Enter retry"
            }
            .into()]
        } else {
            vec![
                "\u{2191}/\u{2193} move".to_string(),
                "\u{2192} select".into(),
            ]
        };
        if !view.filter.is_empty() && screen.back_clears_input {
            hints.push("\u{2190} clear".into());
        } else if self.quit_pending {
            hints.push("Press \u{2190} again to quit".into());
        } else if self.stack.len() > 1 {
            hints.push("\u{2190} back".into());
        } else {
            hints.push("\u{2190} quit (twice)".into());
        }
        if !view.load_failed_required() {
            let entries = view.entries();
            if view.quick_select(&entries) {
                hints.push(
                    if entries.iter().any(|o| o.digit == Some(0)) {
                        "0-9 select"
                    } else {
                        "1-9 select"
                    }
                    .into(),
                );
            }
        }
        if (!screen.load_required && load.is_some_and(|l| l.state() == JobState::Failed))
            || screen
                .background
                .iter()
                .any(|j| j.state() == JobState::Failed)
        {
            hints.push("Ctrl-R retry".into());
        }
        hints.join("  ")
    }

    pub fn frame(&self) -> Frame {
        let (body, cursor_line) = self.body();
        Frame {
            header: self.header(),
            wrap_title: self.view().screen.text_input,
            body,
            cursor_line,
            footer: self.footer(),
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let screen = &self.view().screen;
        Snapshot {
            title: self.title(),
            filter: self.filter(),
            labels: self.labels(),
            footer: self.footer(),
            notice: screen.notice.clone(),
            loading: screen.loading.clone(),
            body: self
                .body()
                .0
                .iter()
                .map(|line| line.iter().map(|(_, t)| t.as_str()).collect())
                .collect(),
            done: self.outcome.is_some(),
            drawn: true,
        }
    }
}

/// Run a picker flow from `first` on the terminal (or the scripted keys
/// tests provide); its result, or `Error::Cancelled` when the user quits.
pub fn pick<V: PickValue, R: 'static>(ctx: &Ctx, first: Screen<V, R>) -> Result<R> {
    pick_path(ctx, vec![first])
}

fn pick_path<V: PickValue, R: 'static>(ctx: &Ctx, path: Vec<Screen<V, R>>) -> Result<R> {
    let outcome = match ctx.ui.next_script() {
        Some(keys) => {
            let (outcome, shown) = term::run_scripted(path, &keys);
            ctx.ui.record(shown);
            outcome
        }
        None => term::run_terminal(path)?,
    };
    match outcome {
        Outcome::Done(result) => Ok(result),
        Outcome::Cancelled(status) => Err(Error::Cancelled(status)),
    }
}
