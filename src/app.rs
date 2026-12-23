//! Drawing, storage and TRNG plumbing for Key Ceremony. All decisions are
//! made by `keygen_core::Ui`; this file maps keys to it, carries out its
//! effects, and draws its state.

use gam::menu::{PixelColor, Point};
use gam::GlyphStyle;
use keygen_core::gen::{format_bits, grouped, guess_time, strength};
use keygen_core::record::is_record_key;
use keygen_core::{Effect, Entropy, EntropyError, Input, Kind, Record, Saved, Screen, Ui};
use precursor_appkit::keys::Key;
use precursor_appkit::layout::ListState;
use precursor_appkit::rng::Trng;
use precursor_appkit::screen::{Screen as Canvas, MARGIN};
use precursor_appkit::store::Store;
use zeroize::Zeroizing;

/// PDDB dictionary. One key per saved value (`k.<16 hex>`).
pub const DICT: &str = "keygen.vault";

#[derive(PartialEq, Eq)]
pub enum Action {
    Stay,
    Leave,
}

/// The hardware TRNG as a fallible core entropy source. An IPC error becomes
/// `EntropyError` and the core discards the whole value.
struct TrngSource<'a>(&'a Trng);

impl Entropy for TrngSource<'_> {
    fn try_u32(&mut self) -> Result<u32, EntropyError> { self.0.try_u32().map_err(|_| EntropyError) }
}

pub struct App {
    /// The list of records could not be read (storage was busy): ask again.
    unlisted: bool,
    /// Some record could not be read: ask again when the app comes back to the front.
    unread: bool,
    canvas: Canvas,
    store: Store,
    trng: Trng,
    health_conn: trng::Trng,
    health: String,
    ui: Ui,
    types_list: ListState,
    saved_list: ListState,
    visible_rows: usize,
}

fn to_input(key: Key) -> Input {
    match key {
        Key::Up => Input::Up,
        Key::Down => Input::Down,
        Key::Left => Input::Left,
        Key::Right => Input::Right,
        Key::Enter => Input::Enter,
        Key::Backspace => Input::Backspace,
        Key::F(n) => Input::F(n),
        Key::Char(c) => Input::Char(c),
    }
}

/// Summarise the TRNG server's error counters for the configure screen.
fn trng_health(t: &trng::Trng) -> String {
    match t.get_error_stats() {
        Ok(e) => {
            let n = e.excursion_errs.iter().filter(|x| x.is_some()).count() as u32
                + [e.av_repcount_errs, e.av_adaptive_errs, e.ro_repcount_errs, e.ro_adaptive_errs]
                    .iter()
                    .map(|x| x.unwrap_or(0) as u32)
                    .sum::<u32>()
                + e.nist_errs;
            if n == 0 {
                "TRNG health: no errors logged".into()
            } else {
                format!("TRNG health: {n} errors logged since boot")
            }
        }
        Err(_) => "TRNG health: unavailable".into(),
    }
}

impl App {
    pub fn new(xns: &xous_names::XousNames, canvas: Canvas, store: Store) -> Self {
        let trng = Trng::new(xns).expect("can't connect to TRNG");
        let health_conn = trng::Trng::new(xns).expect("can't connect to TRNG");
        let health = trng_health(&health_conn);
        let mut app = Self {
            unlisted: false, unread: false, canvas,
            store,
            trng,
            health_conn,
            health,
            ui: Ui::new(),
            types_list: ListState::default(),
            saved_list: ListState::default(),
            visible_rows: 1,
        };
        app.reload();
        app
    }

    pub fn screen(&self) -> &Canvas { &self.canvas }

    pub fn needs_tick(&self) -> bool { self.ui.showing_secret() }

    /// (Re)load saved keys. Runs at start and whenever a basis is locked or
    /// unlocked, so nothing from a just-locked basis stays in memory or on screen.
    pub fn reload(&mut self) {
        let mut saved = Vec::new();
        let mut unreadable = 0;
        (self.unlisted, self.unread) = (false, false);
        match self.store.keys() {
            Ok(names) => {
                for name in names.into_iter().filter(|n| is_record_key(n)) {
                    match self.store.read_bytes(&name) {
                        Ok(Some(bytes)) => {
                            let bytes = Zeroizing::new(bytes);
                            match Record::parse(&bytes) {
                                Ok(record) => saved.push(Saved { key: name, record }),
                                Err(e) => {
                                    log::warn!("record {} unreadable: {:?}", name, e);
                                    unreadable += 1;
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            self.unread = true;
                            log::warn!("couldn't read {}: {:?}", name, e);
                            unreadable += 1;
                        }
                    }
                }
            }
            Err(e) => {
                self.unlisted = true;
                log::error!("couldn't list keys: {:?}", e);
                self.ui.status = "Storage was busy: saved keys not shown. Press a key.".into();
            }
        }
        self.ui.set_saved(saved, unreadable);
        self.draw();
    }

    pub fn on_key(&mut self, key: Key) -> Action {
        // Never go on as if nothing were stored.
        if self.unlisted && !matches!(key, Key::Backspace | Key::F(4)) {
            self.ui.status.clear();
            self.reload();
            if self.unlisted {
                return Action::Stay;
            }
        }
        let effect = self.ui.on_key(to_input(key), &mut TrngSource(&self.trng));
        match effect {
            Effect::None => {}
            Effect::Leave => return Action::Leave,
            Effect::Save(key, record) => self.save(key, record),
            Effect::Delete(key) => match self.store.delete(&key) {
                Ok(()) => self.ui.on_deleted(&key),
                Err(e) => {
                    log::error!("delete failed: {:?}", e);
                    self.ui.on_delete_failed(&e.kind().to_string());
                }
            },
        }
        if self.ui.screen == Screen::Configure {
            self.health = trng_health(&self.health_conn);
        }
        Action::Stay
    }

    fn save(&mut self, key: String, record: Record) {
        let bytes = match serde_json::to_vec(&record) {
            Ok(b) => Zeroizing::new(b),
            Err(_) => {
                self.ui.on_save_failed("encoding");
                return;
            }
        };
        match self.store.write_bytes(&key, &bytes) {
            Ok(()) => {
                let basis = self.store.basis_of(&key).ok().flatten();
                self.ui.on_saved(key, record, basis.as_deref());
            }
            Err(e) => {
                log::error!("save failed: {:?}", e.kind());
                self.ui.on_save_failed(&e.kind().to_string());
            }
        }
    }

    pub fn on_tick(&mut self) {
        let hid = self.ui.on_tick();
        if hid || self.ui.seconds_left() % 10 == 0 {
            self.draw();
        }
    }

    pub fn on_foreground(&mut self) {
        self.canvas.refresh_size();
        if self.unlisted || self.unread {
            self.ui.status.clear();
            self.reload();
        }
        self.health = trng_health(&self.health_conn);
        self.draw();
    }

    /// Take secrets off the display when another app comes to the front.
    pub fn on_background(&mut self) { self.ui.on_background(); }

    fn footer_and_status(&self, hint: &str) -> isize {
        let bottom = self.canvas.footer(hint);
        if self.ui.status.is_empty() {
            return bottom;
        }
        let h = self.canvas.line_height(GlyphStyle::Small);
        self.canvas.text(bottom - h, GlyphStyle::Small, &self.ui.status);
        bottom - h
    }

    fn draw_value(&self, top: isize, bottom: isize, kind: Kind, value: &str) -> isize {
        if matches!(kind, Kind::Password | Kind::WpaKey | Kind::Pin) {
            return self.draw_letters(top + 6, kind, value);
        }
        if matches!(kind, Kind::Passphrase | Kind::Mnemonic) {
            return self.draw_words(top + 6, kind, value);
        }
        let shown = grouped(value, 4);
        let w = self.canvas.size().x;
        let used = self.canvas.text_in(Point::new(MARGIN, top), Point::new(w - MARGIN, bottom), GlyphStyle::Monospace, &shown);
        top + used + 6
    }

    /// Numbered words, never broken across lines: down the left column, then the right.
    fn draw_words(&self, top: isize, kind: Kind, value: &str) -> isize {
        let s = &self.canvas;
        let step = s.line_height(GlyphStyle::Monospace) + 4;
        let half = (s.size().x - 2 * MARGIN) / 2;
        let sep = if kind == Kind::Passphrase { '-' } else { ' ' };
        let rows = value.split(sep).count().div_ceil(2);
        for (i, word) in value.split(sep).enumerate() {
            let p = Point::new(MARGIN + 6 + (i / rows) as isize * half, top + (i % rows) as isize * step);
            s.text_in(Point::new(p.x, p.y + 2), Point::new(p.x + 24, p.y + step), GlyphStyle::Small, &(i + 1).to_string());
            s.text_in(Point::new(p.x + 24, p.y), Point::new(p.x + half - 8, p.y + step), GlyphStyle::Monospace, word);
        }
        let y = top + rows as isize * step + 4;
        if kind == Kind::Mnemonic {
            return y;
        }
        y + s.text(y, GlyphStyle::Small, "The passphrase is these words joined by hyphens.") + 6
    }

    /// One character to a box, for copying by hand: a bar under a capital and a dot
    /// under a digit, so O and 0, I and l and 1 can be told apart.
    fn draw_letters(&self, top: isize, kind: Kind, value: &str) -> isize {
        const STEP: isize = 20;
        let s = &self.canvas;
        let h = s.line_height(GlyphStyle::Monospace);
        // Whole groups of four, with a gap after each.
        let across = (s.size().x - 2 * MARGIN) / (4 * STEP + 8) * 4;
        let mut marks = Vec::new();
        for (i, c) in value.chars().enumerate() {
            let (col, row) = (i as isize % across, i as isize / across);
            let p = Point::new(MARGIN + 8 + col * STEP + col / 4 * 8, top + row * (h + 14));
            s.text_in(p, Point::new(p.x + STEP - 2, p.y + h), GlyphStyle::Monospace, c.encode_utf8(&mut [0; 4]));
            if kind != Kind::Pin && c.is_ascii_uppercase() {
                marks.push((Point::new(p.x, p.y + h + 1), Point::new(p.x + 6, p.y + h + 2)));
            } else if kind != Kind::Pin && c.is_ascii_digit() {
                marks.push((Point::new(p.x + 2, p.y + h + 1), Point::new(p.x + 4, p.y + h + 3)));
            }
        }
        s.fill_rects(marks, PixelColor::Dark);
        let rows = (value.chars().count() as isize + across - 1) / across;
        let y = top + rows * (h + 14);
        if kind == Kind::Pin {
            return y;
        }
        y + s.text(y, GlyphStyle::Small, "A bar marks a capital, a dot a digit. No spaces.") + 6
    }

    pub fn draw(&mut self) {
        self.canvas.clear();
        match self.ui.screen {
            Screen::Types => self.draw_types(),
            Screen::Configure => self.draw_configure(),
            Screen::Result => self.draw_result(),
            Screen::Label => self.draw_label(),
            Screen::Saved => self.draw_saved(),
            Screen::View => self.draw_view(),
            Screen::ConfirmDelete => self.draw_confirm(),
        }
        self.canvas.flush();
    }

    fn draw_types(&mut self) {
        let top = self.canvas.header("Key Ceremony");
        let bottom = self.footer_and_status("↑↓ move · ⏎ select · S saved · Backspace quit");
        let labels: Vec<&str> = Kind::ALL.iter().map(|k| k.label()).collect();
        self.types_list.selected = self.ui.type_cursor;
        self.types_list.clamp(labels.len(), self.visible_rows);
        self.visible_rows = self.canvas.list(top, bottom, &labels, &self.types_list).max(1);
    }

    fn draw_configure(&self) {
        let k = self.ui.kind;
        let mut y = self.canvas.header(k.label());
        let bottom = self.footer_and_status("←→ length · ⏎ generate · Backspace back");
        let t = self.ui.entropy_tenths();
        y += self.canvas.text(y, GlyphStyle::Small, k.description());
        y += 6;
        y += self.canvas.text(y, GlyphStyle::Regular, &format!("Length: {} {}", self.ui.length, k.unit()));
        y += self.canvas.text(y, GlyphStyle::Regular, &format!("Entropy: {}", format_bits(t)));
        y = self.draw_scale(y + 6, t);
        y += 8;
        y = self.canvas.para(y, bottom, GlyphStyle::Regular, &format!("At a trillion guesses a second, finding it takes {}.", guess_time(t)));
        if k == Kind::Pin {
            y = self.canvas.para(y + 4, bottom, GlyphStyle::Small, "Use a PIN only where the number of tries is limited, as on a card.");
        }
        y += 8;
        if y < bottom {
            self.canvas.text(y, GlyphStyle::Small, &self.health);
        }
    }

    /// The entropy on a scale to 128 bits, with where each strength begins.
    fn draw_scale(&self, y: isize, tenths: u32) -> isize {
        const MARKS: [(u32, &str); 5] = [(0, "weak"), (40, "moderate"), (64, "good"), (80, "strong"), (112, "excellent")];
        let s = &self.canvas;
        let small = s.line_height(GlyphStyle::Small);
        let width = s.size().x - 2 * MARGIN;
        let x = |bits: u32| MARGIN + width * bits as isize / 128;
        s.frame(Point::new(MARGIN, y), Point::new(MARGIN + width, y + 15), 1);
        s.fill(Point::new(MARGIN, y), Point::new(MARGIN + width * tenths.min(1280) as isize / 1280, y + 15), PixelColor::Dark);
        for (bits, _) in &MARKS[1..] {
            s.line(Point::new(x(*bits), y + 16), Point::new(x(*bits), y + 21));
        }
        let name = strength(tenths);
        let from = MARKS.iter().rev().find(|(bits, _)| tenths / 10 >= *bits).map_or(0, |m| m.0);
        let left = x(from).min(MARGIN + width - 74);
        s.text_in(Point::new(left, y + 23), Point::new(left + 90, y + 23 + small), GlyphStyle::Bold, name);
        y + 26 + s.line_height(GlyphStyle::Bold)
    }

    fn draw_result(&self) {
        let k = self.ui.kind;
        let top = self.canvas.header(&format!("{} · {} {}", k.label(), self.ui.length, k.unit()));
        let bottom = self.footer_and_status("R new · S save · Backspace back");
        let Some(v) = self.ui.current.as_ref() else { return };
        let t = self.ui.entropy_tenths();
        let mut y = self.draw_value(top, bottom - 60, k, v.expose());
        y += self.canvas.text(y, GlyphStyle::Small, &format!("{} · {}", format_bits(t), strength(t)));
        self.canvas.text(y, GlyphStyle::Small, &format!("Hides in about {} s", self.ui.seconds_left()));
    }

    fn draw_label(&self) {
        let mut y = self.canvas.header("Save to vault");
        let bottom = self.footer_and_status("⏎ save · F4 cancel");
        y += self.canvas.text(y, GlyphStyle::Regular, "Label (optional):");
        let mut line = Zeroizing::new(String::with_capacity(self.ui.label.len() + 1));
        line.push_str(&self.ui.label);
        line.push('_');
        y += self.canvas.text(y, GlyphStyle::Regular, &line);
        y += 6;
        let basis = self.store.target_basis().unwrap_or_else(|| "?".into());
        y = self.canvas.para(y, bottom, GlyphStyle::Small, &format!("New keys go to basis: {basis}"));
        let note = "The value is stored as it is shown. The PDDB encrypts it, but anyone who can unlock this basis can read it.";
        self.canvas.para(y, bottom, GlyphStyle::Small, note);
    }

    fn draw_saved(&mut self) {
        let n = self.ui.saved.len();
        let top = self.canvas.header(&format!("Saved keys ({n})"));
        let mut bottom = self.footer_and_status("⏎ view · D delete · Backspace back");
        if self.ui.unreadable > 0 {
            let h = self.canvas.line_height(GlyphStyle::Small);
            self.canvas.text(bottom - h, GlyphStyle::Small, &format!("{} unreadable record(s) left untouched", self.ui.unreadable));
            bottom -= h;
        }
        if n == 0 {
            self.canvas.text(top + 10, GlyphStyle::Regular, "No saved keys. Generate one and press S.");
            return;
        }
        let labels: Vec<String> = self
            .ui
            .saved
            .iter()
            .map(|s| format!("{} · {}", s.record.title(), format_bits(s.record.bits_tenths)))
            .collect();
        self.saved_list.selected = self.ui.saved_cursor;
        self.saved_list.clamp(n, self.visible_rows);
        self.visible_rows = self.canvas.list(top, bottom, &labels, &self.saved_list).max(1);
    }

    fn draw_view(&self) {
        let Some(s) = self.ui.selected() else { return };
        let r = &s.record;
        let mut y = self.canvas.header(&r.title());
        let bottom = self.footer_and_status("D delete · Backspace back");
        y += self.canvas.text(
            y,
            GlyphStyle::Small,
            &format!("{} · {} {} · {}", r.kind.label(), r.length, r.kind.unit(), format_bits(r.bits_tenths)),
        );
        let y = self.draw_value(y + 4, bottom - 30, r.kind, r.value.expose());
        self.canvas.text(y, GlyphStyle::Small, &format!("Hides in about {} s", self.ui.seconds_left()));
    }

    fn draw_confirm(&self) {
        let Some(s) = self.ui.selected() else { return };
        let mut y = self.canvas.header("Delete saved key?");
        self.footer_and_status("Y delete · any other key cancels");
        y += self.canvas.text(y, GlyphStyle::Regular, &s.record.title());
        y += 6;
        let note = "Removes the PDDB key. Old flash pages are not overwritten immediately.";
        self.canvas.text_in(Point::new(MARGIN, y), Point::new(self.canvas.size().x - MARGIN, y + 80), GlyphStyle::Small, note);
    }
}
