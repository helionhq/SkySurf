//! Embedded-font text measurement, truncation, wrapping, and alpha compositing.
//!
//! Fonts are compiled into the binary via `include_bytes!` (zero runtime file dependencies) and
//! parsed once per process. Rasterized glyphs are cached behind a `parking_lot::Mutex`, so after a
//! glyph's first use every subsequent draw is an O(1) hash lookup plus a coverage blit.

use crate::theme::Rgba;
use fontdue::{Font, FontSettings, Metrics};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use tiny_skia::Pixmap;

static UI_SANS_REGULAR: &[u8] = include_bytes!("../assets/fonts/UiSans-Regular.ttf");
static UI_SANS_BOLD: &[u8] = include_bytes!("../assets/fonts/UiSans-Bold.ttf");
static JETBRAINS_MONO: &[u8] = include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf");

/// Upper bound on cached glyph bitmaps before the cache is flushed (keeps memory bounded when
/// rendering long streams of unusual characters at many DPI scales).
const MAX_CACHED_GLYPHS: usize = 4096;

pub const ELLIPSIS: char = '…';

/// Private-use codepoint emitted by [`TextEngine::wrap_untruncated`] for each significant space
/// that a line break would otherwise hide. It renders as a synthesized open-box `␣` glyph, so it
/// can never be confused with a literal `·` (or any other character) in the source text; literal
/// occurrences of this codepoint in the input are reversibly escaped (see [`ESCAPE_INTRODUCER`]).
pub const WS_MARKER: char = '\u{E000}';
/// Private-use codepoint that `wrap_untruncated` emits ONLY to introduce an escape: a literal
/// [`WS_MARKER`] in the input becomes `ESCAPE_INTRODUCER` + `E000`, and a literal
/// `ESCAPE_INTRODUCER` becomes `ESCAPE_INTRODUCER` + `E001`. Because every literal introducer is
/// itself escaped, the output is reversible and literal U+E000, U+E001 and U+FFFD all stay
/// distinguishable. It renders as a synthesized slashed box.
pub const ESCAPE_INTRODUCER: char = '\u{E001}';

/// Duration of one shimmer sweep across status text.
pub const SHIMMER_PERIOD_MS: u64 = 1700;

/// Horizontal center (physical px) of the shimmer highlight band at `tick_ms` for text spanning
/// `[x, x + width)`: sweeps from `x − 60·scale` to `x + width + 60·scale` once per period.
pub fn shimmer_center(x: f32, width: f32, tick_ms: u64, scale: f32) -> f32 {
    let t = (tick_ms % SHIMMER_PERIOD_MS) as f32 / SHIMMER_PERIOD_MS as f32;
    let lead = 60.0 * scale;
    (x - lead) + t * (width + lead * 2.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FontKind {
    Regular,
    Bold,
    Mono,
}

struct Fonts {
    regular: Font,
    bold: Font,
    mono: Font,
}

fn load(bytes: &'static [u8], scale: f32) -> Font {
    let settings = FontSettings {
        scale,
        ..FontSettings::default()
    };
    Font::from_bytes(bytes, settings).expect("embedded Skysurf font must parse")
}

fn fonts() -> &'static Fonts {
    static FONTS: OnceLock<Fonts> = OnceLock::new();
    FONTS.get_or_init(|| Fonts {
        regular: load(UI_SANS_REGULAR, 40.0),
        bold: load(UI_SANS_BOLD, 40.0),
        mono: load(JETBRAINS_MONO, 40.0),
    })
}

impl Fonts {
    fn get(&self, kind: FontKind) -> &Font {
        match kind {
            FontKind::Regular => &self.regular,
            FontKind::Bold => &self.bold,
            FontKind::Mono => &self.mono,
        }
    }

    fn has_any(&self, ch: char) -> bool {
        ch.is_whitespace()
            || self.regular.has_glyph(ch)
            || self.bold.has_glyph(ch)
            || self.mono.has_glyph(ch)
    }

    /// Resolves the font that actually contains `ch`, falling back across the embedded set.
    fn resolve(&self, kind: FontKind, ch: char) -> (FontKind, &Font) {
        let primary = self.get(kind);
        if primary.has_glyph(ch) || ch.is_whitespace() {
            return (kind, primary);
        }
        for alt in [FontKind::Regular, FontKind::Mono, FontKind::Bold] {
            if alt != kind && self.get(alt).has_glyph(ch) {
                return (alt, self.get(alt));
            }
        }
        (kind, primary)
    }
}

/// A rasterized glyph: fontdue metrics + 8-bit coverage bitmap.
pub struct Glyph {
    pub metrics: Metrics,
    pub coverage: Vec<u8>,
}

type GlyphKey = (FontKind, u16, char);

/// Thread-safe glyph cache + text layout engine.
pub struct TextEngine {
    cache: Mutex<HashMap<GlyphKey, Arc<Glyph>>>,
}

impl Default for TextEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// Quantizes a pixel size into tenths for cache keying.
#[inline]
fn size_tenths(px: f32) -> u16 {
    (px.clamp(1.0, 400.0) * 10.0).round() as u16
}

/// Characters that should never be drawn as glyph boxes.
#[inline]
fn sanitize(ch: char) -> char {
    match ch {
        '\n' | '\r' | '\t' => ' ',
        c if c.is_control() => ' ',
        c => c,
    }
}

impl TextEngine {
    pub fn new() -> Self {
        // Warm the shared font parse so the first frame is not penalized.
        let _ = fonts();
        Self {
            cache: Mutex::new(HashMap::with_capacity(512)),
        }
    }

    /// Returns a cached glyph, rasterizing on first use.
    pub fn glyph(&self, kind: FontKind, px: f32, ch: char) -> Arc<Glyph> {
        let ch = sanitize(ch);
        let key = (kind, size_tenths(px), ch);
        if let Some(g) = self.cache.lock().get(&key) {
            return Arc::clone(g);
        }
        // Rasterize outside the lock so concurrent renderers do not serialize on it.
        let size = key.1 as f32 / 10.0;
        let f = fonts();
        // The whitespace marker and escape introducer are ALWAYS synthesized, even if an embedded
        // font maps those private-use codepoints, so they keep their unmistakable shapes.
        let marker = if ch == WS_MARKER || ch == ESCAPE_INTRODUCER {
            synthesize(ch, size, kind == FontKind::Bold)
        } else {
            None
        };
        let glyph = if let Some(g) = marker {
            g
        } else if f.has_any(ch) {
            let (_, font) = f.resolve(kind, ch);
            let (metrics, coverage) = font.rasterize(ch, size);
            Glyph { metrics, coverage }
        } else if let Some(g) = synthesize(ch, size, kind == FontKind::Bold) {
            g
        } else if !ch.is_whitespace() {
            // Unmapped non-whitespace codepoint (e.g. CJK or emoji): draw a visible replacement
            // glyph rather than blank space so typed or received characters never disappear.
            synthesize_replacement_glyph(size, kind == FontKind::Bold).unwrap_or_else(|| {
                let (metrics, coverage) = f.get(kind).rasterize('?', size);
                Glyph { metrics, coverage }
            })
        } else {
            let (metrics, _) = f.get(kind).rasterize(' ', size);
            Glyph {
                metrics,
                coverage: Vec::new(),
            }
        };
        let glyph = Arc::new(glyph);
        let mut cache = self.cache.lock();
        if cache.len() >= MAX_CACHED_GLYPHS {
            cache.clear();
        }
        Arc::clone(cache.entry(key).or_insert(glyph))
    }

    /// True if `ch` renders as a real glyph (embedded font or vector-synthesized symbol).
    pub fn can_render(&self, ch: char) -> bool {
        fonts().has_any(sanitize(ch)) || is_synthesized(ch)
    }

    /// Number of glyph bitmaps currently cached.
    pub fn cached_glyphs(&self) -> usize {
        self.cache.lock().len()
    }

    fn kern(&self, kind: FontKind, px: f32, a: char, b: char) -> f32 {
        let f = fonts();
        let (ka, fa) = f.resolve(kind, a);
        let (kb, _) = f.resolve(kind, b);
        if ka != kb {
            return 0.0;
        }
        fa.horizontal_kern(a, b, size_tenths(px) as f32 / 10.0)
            .unwrap_or(0.0)
    }

    /// Advance width of a single string in physical pixels.
    pub fn measure(&self, kind: FontKind, px: f32, text: &str) -> f32 {
        let mut w = 0.0;
        let mut prev: Option<char> = None;
        for ch in text.chars().map(sanitize) {
            if let Some(p) = prev {
                w += self.kern(kind, px, p, ch);
            }
            w += self.glyph(kind, px, ch).metrics.advance_width;
            prev = Some(ch);
        }
        w
    }

    /// Ascender height of capital letters (used for optical vertical centering).
    pub fn cap_height(&self, kind: FontKind, px: f32) -> f32 {
        let g = self.glyph(kind, px, 'H');
        if g.metrics.height > 0 {
            g.metrics.height as f32
        } else {
            px * 0.7
        }
    }

    /// Truncates `text` with a trailing `…` so it fits `max_w` (returns the input when it fits).
    pub fn ellipsize(&self, kind: FontKind, px: f32, text: &str, max_w: f32) -> String {
        let clean: String = text.chars().map(sanitize).collect();
        let clean = clean.trim();
        if max_w <= 0.0 {
            return String::new();
        }
        if self.measure(kind, px, clean) <= max_w {
            return clean.to_string();
        }
        let ell_w = self.glyph(kind, px, ELLIPSIS).metrics.advance_width;
        if ell_w > max_w {
            return String::new();
        }
        let budget = max_w - ell_w;
        let mut out = String::with_capacity(clean.len());
        let mut w = 0.0;
        let mut prev: Option<char> = None;
        for ch in clean.chars() {
            let mut adv = self.glyph(kind, px, ch).metrics.advance_width;
            if let Some(p) = prev {
                adv += self.kern(kind, px, p, ch);
            }
            if w + adv > budget {
                break;
            }
            w += adv;
            out.push(ch);
            prev = Some(ch);
        }
        let mut out = out.trim_end().to_string();
        out.push(ELLIPSIS);
        out
    }

    /// Keeps the *end* of `text` visible, prefixing `…` when it overflows (for text input fields).
    pub fn ellipsize_start(&self, kind: FontKind, px: f32, text: &str, max_w: f32) -> String {
        let clean: String = text.chars().map(sanitize).collect();
        if max_w <= 0.0 {
            return String::new();
        }
        if self.measure(kind, px, &clean) <= max_w {
            return clean;
        }
        let ell_w = self.glyph(kind, px, ELLIPSIS).metrics.advance_width;
        if ell_w > max_w {
            return String::new();
        }
        let budget = max_w - ell_w;
        let mut w = 0.0;
        let mut kept: Vec<char> = Vec::new();
        let mut next: Option<char> = None;
        for ch in clean.chars().rev() {
            let mut adv = self.glyph(kind, px, ch).metrics.advance_width;
            if let Some(n) = next {
                adv += self.kern(kind, px, ch, n);
            }
            if w + adv > budget {
                break;
            }
            w += adv;
            kept.push(ch);
            next = Some(ch);
        }
        kept.reverse();
        while !kept.is_empty() {
            let tail: String = kept.iter().collect();
            let candidate = format!("{ELLIPSIS}{}", tail.trim_start());
            if self.measure(kind, px, &candidate) <= max_w {
                return candidate;
            }
            kept.remove(0);
        }
        ELLIPSIS.to_string()
    }

    /// Keeps both the beginning and end of `text` visible with a middle `…` when it overflows.
    pub fn ellipsize_middle(&self, kind: FontKind, px: f32, text: &str, max_w: f32) -> String {
        let clean: String = text.chars().map(sanitize).collect();
        let clean = clean.trim();
        if max_w <= 0.0 {
            return String::new();
        }
        if self.measure(kind, px, clean) <= max_w {
            return clean.to_string();
        }
        let ell_w = self.glyph(kind, px, ELLIPSIS).metrics.advance_width;
        if ell_w > max_w {
            return String::new();
        }
        let budget = max_w - ell_w;
        // Allocate ~45% to the head (action/command verb) and ~55% to the tail (target path/args).
        let head_budget = budget * 0.45;
        let tail_budget = budget - head_budget;
        let mut head_chars: Vec<char> = Vec::new();
        let mut hw = 0.0;
        let mut prev: Option<char> = None;
        for ch in clean.chars() {
            let mut adv = self.glyph(kind, px, ch).metrics.advance_width;
            if let Some(p) = prev {
                adv += self.kern(kind, px, p, ch);
            }
            if hw + adv > head_budget {
                break;
            }
            hw += adv;
            head_chars.push(ch);
            prev = Some(ch);
        }
        let mut tail_chars: Vec<char> = Vec::new();
        let mut tw = 0.0;
        let mut next: Option<char> = None;
        for ch in clean.chars().rev() {
            let mut adv = self.glyph(kind, px, ch).metrics.advance_width;
            if let Some(n) = next {
                adv += self.kern(kind, px, ch, n);
            }
            if tw + adv > tail_budget {
                break;
            }
            tw += adv;
            tail_chars.push(ch);
            next = Some(ch);
        }
        tail_chars.reverse();
        loop {
            let head: String = head_chars.iter().collect();
            let tail: String = tail_chars.iter().collect();
            let assembled = format!("{}{ELLIPSIS}{}", head.trim_end(), tail.trim_start());
            if self.measure(kind, px, &assembled) <= max_w {
                return assembled;
            }
            if !tail_chars.is_empty() {
                tail_chars.remove(0);
            } else if !head_chars.is_empty() {
                head_chars.pop();
            } else {
                return ELLIPSIS.to_string();
            }
        }
    }

    /// Wraps `text` into lines each no wider than `max_w` WITHOUT truncating or dropping any
    /// characters, preserving significant whitespace (repeated spaces, leading/trailing spaces,
    /// and spaces at line-break boundaries rendered explicitly with [`WS_MARKER`] (drawn as `␣`)
    /// when a wrap would otherwise hide them; literal marker/introducer codepoints are reversibly
    /// escaped via [`ESCAPE_INTRODUCER`]). Long tokens like file paths split cleanly across lines.
    /// Used for security confirmation prompts so every argument remains readable before approval.
    pub fn wrap_untruncated(&self, kind: FontKind, px: f32, text: &str, max_w: f32) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        if max_w <= 0.0 {
            return lines;
        }
        let push_char_wrapped = |out: &mut Vec<String>, cur: &mut String, s: &str| {
            for ch in s.chars() {
                let mut cand = cur.clone();
                cand.push(ch);
                if !cur.is_empty() && self.measure(kind, px, &cand) > max_w {
                    out.push(std::mem::take(cur));
                }
                cur.push(ch);
            }
        };

        let paragraphs: Vec<&str> = text.split('\n').collect();
        for (p_idx, para) in paragraphs.iter().enumerate() {
            let mut clean = String::with_capacity(para.len());
            for c in para.chars() {
                match c {
                    '\t' => clean.push(' '),
                    WS_MARKER => {
                        clean.push(ESCAPE_INTRODUCER);
                        clean.push_str("E000");
                    }
                    ESCAPE_INTRODUCER => {
                        clean.push(ESCAPE_INTRODUCER);
                        clean.push_str("E001");
                    }
                    c => clean.push(sanitize(c)),
                }
            }
            if clean.is_empty() {
                if p_idx + 1 < paragraphs.len() || !lines.is_empty() {
                    lines.push(String::new());
                }
                continue;
            }

            // Tokenize into alternating runs of spaces (`is_ws = true`) and non-spaces (`false`),
            // preserving exact run lengths without collapsing repeated spaces.
            let mut runs: Vec<(bool, String)> = Vec::new();
            for ch in clean.chars() {
                let is_ws = ch == ' ';
                if let Some((last_ws, buf)) = runs.last_mut() {
                    if *last_ws == is_ws {
                        buf.push(ch);
                        continue;
                    }
                }
                runs.push((is_ws, ch.to_string()));
            }

            let mut cur = String::new();
            let mut idx = 0usize;
            while idx < runs.len() {
                let (is_ws, ref token) = runs[idx];
                if !is_ws {
                    let cand = format!("{cur}{token}");
                    if self.measure(kind, px, &cand) <= max_w {
                        cur = cand;
                    } else {
                        if !cur.is_empty() {
                            lines.push(std::mem::take(&mut cur));
                        }
                        if self.measure(kind, px, token) <= max_w {
                            cur.push_str(token);
                        } else {
                            push_char_wrapped(&mut lines, &mut cur, token);
                        }
                    }
                    idx += 1;
                    continue;
                }

                // Whitespace run: preserve verbatim when bounded on both sides on the same row.
                let is_leading = cur.is_empty();
                let next_word = runs.get(idx + 1).filter(|(ws, _)| !ws).map(|(_, w)| w);
                if let Some(word) = next_word {
                    if !is_leading {
                        let cand_with_word = format!("{cur}{token}{word}");
                        if self.measure(kind, px, &cand_with_word) <= max_w {
                            // Both the exact whitespace run (including repeated spaces like `  `)
                            // and the following word fit on this row verbatim!
                            cur = cand_with_word;
                            idx += 2;
                            continue;
                        }
                        // Wrapping here: a line break would hide the whitespace separator, so
                        // render the exact separator count explicitly with markers before wrapping.
                        let visible_ws: String =
                            std::iter::repeat_n(WS_MARKER, token.len()).collect();
                        let cand_tail = format!("{cur}{visible_ws}");
                        if self.measure(kind, px, &cand_tail) <= max_w {
                            lines.push(cand_tail);
                            cur.clear();
                        } else {
                            lines.push(std::mem::take(&mut cur));
                            push_char_wrapped(&mut lines, &mut cur, &visible_ws);
                        }
                        idx += 1;
                        continue;
                    }
                }

                // Leading or trailing whitespace at a line boundary: render explicitly with markers
                // so significant spaces (e.g. trailing space in a quoted filename) stay visible.
                let visible_ws: String = std::iter::repeat_n(WS_MARKER, token.len()).collect();
                let cand = format!("{cur}{visible_ws}");
                if self.measure(kind, px, &cand) <= max_w {
                    cur = cand;
                } else {
                    if !cur.is_empty() {
                        lines.push(std::mem::take(&mut cur));
                    }
                    push_char_wrapped(&mut lines, &mut cur, &visible_ws);
                }
                idx += 1;
            }
            if !cur.is_empty() {
                lines.push(cur);
            }
        }
        lines
    }

    /// Greedy word wrap into at most `max_lines` lines, each no wider than `max_w`.
    /// Explicit newline characters (`\n`) start a new visual line so multi-line on-screen
    /// callouts and bulleted notes render cleanly. The last line is ellipsized if text remains.
    pub fn wrap(
        &self,
        kind: FontKind,
        px: f32,
        text: &str,
        max_w: f32,
        max_lines: usize,
    ) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        if max_lines == 0 || max_w <= 0.0 {
            return lines;
        }
        let paragraphs: Vec<&str> = text.split('\n').collect();
        for (p_idx, para) in paragraphs.iter().enumerate() {
            let words: Vec<&str> = para.split_whitespace().collect();
            if words.is_empty() {
                // Preserve intentional blank lines between non-empty paragraphs (e.g. `First\n\nSecond`).
                let has_more = paragraphs[p_idx + 1..].iter().any(|p| !p.trim().is_empty());
                if !lines.is_empty() && has_more {
                    if lines.len() + 1 == max_lines {
                        if let Some(last) = lines.last_mut() {
                            *last = self.ellipsize(kind, px, &format!("{last}..."), max_w);
                        }
                        return lines;
                    }
                    lines.push(String::new());
                }
                continue;
            }
            let mut current = String::new();
            let mut i = 0;
            while i < words.len() {
                let word = words[i];
                let candidate = if current.is_empty() {
                    word.to_string()
                } else {
                    format!("{current} {word}")
                };
                if self.measure(kind, px, &candidate) <= max_w {
                    current = candidate;
                    i += 1;
                    continue;
                }
                if current.is_empty() {
                    current = self.ellipsize(kind, px, word, max_w);
                    i += 1;
                }
                if lines.len() + 1 == max_lines {
                    let rest = std::iter::once(current.as_str())
                        .chain(words[i..].iter().copied())
                        .collect::<Vec<_>>()
                        .join(" ");
                    lines.push(self.ellipsize(kind, px, &rest, max_w));
                    return lines;
                }
                lines.push(std::mem::take(&mut current));
            }
            if !current.is_empty() {
                let has_more = paragraphs[p_idx + 1..].iter().any(|p| !p.trim().is_empty());
                if lines.len() + 1 == max_lines && has_more {
                    lines.push(self.ellipsize(kind, px, &format!("{current}..."), max_w));
                    return lines;
                }
                lines.push(current);
                if lines.len() >= max_lines {
                    return lines;
                }
            }
        }
        lines
    }

    /// Draws `text` with its baseline at `(x, baseline)` (physical pixels), clipped to
    /// `[clip_x0, clip_x1)` horizontally. Returns the pen advance.
    pub fn draw_clipped(
        &self,
        pm: &mut Pixmap,
        kind: FontKind,
        px: f32,
        text: &str,
        x: f32,
        baseline: f32,
        color: Rgba,
        clip_x0: f32,
        clip_x1: f32,
    ) -> f32 {
        let pw = pm.width() as i32;
        let ph = pm.height() as i32;
        let cx0 = clip_x0.max(0.0).floor() as i32;
        let cx1 = (clip_x1.min(pw as f32)).ceil() as i32;
        let mut pen = x;
        let mut prev: Option<char> = None;
        let baseline_px = baseline.round();
        for ch in text.chars().map(sanitize) {
            if let Some(p) = prev {
                pen += self.kern(kind, px, p, ch);
            }
            let g = self.glyph(kind, px, ch);
            let m = g.metrics;
            if m.width > 0 && m.height > 0 && color.a > 0 {
                let gx = (pen + m.xmin as f32).round() as i32;
                let gy = baseline_px as i32 - m.ymin - m.height as i32;
                blit_coverage(
                    pm.data_mut(),
                    pw,
                    ph,
                    &g.coverage,
                    m.width,
                    m.height,
                    gx,
                    gy,
                    color,
                    cx0,
                    cx1,
                );
            }
            pen += m.advance_width;
            prev = Some(ch);
        }
        pen - x
    }

    /// Draws `text` like [`Self::draw_clipped`], but colors every glyph pixel by its physical
    /// column: `color_at(x)` is evaluated once per column of the visible span (cheap: a few hundred
    /// calls per line) and the resulting colors are blitted per pixel. Returns the pen advance.
    pub fn draw_column_colored(
        &self,
        pm: &mut Pixmap,
        kind: FontKind,
        px: f32,
        text: &str,
        x: f32,
        baseline: f32,
        color_at: &dyn Fn(f32) -> Rgba,
        clip_x0: f32,
        clip_x1: f32,
    ) -> f32 {
        let pw = pm.width() as i32;
        let ph = pm.height() as i32;
        let tw = self.measure(kind, px, text);
        let cx0 = clip_x0.max(0.0).max(x - px).floor() as i32;
        let cx1 = clip_x1.min(pw as f32).min(x + tw + px).ceil() as i32;
        if cx1 <= cx0 {
            return tw;
        }
        let cols: Vec<Rgba> = (cx0..cx1).map(|c| color_at(c as f32 + 0.5)).collect();
        let mut pen = x;
        let mut prev: Option<char> = None;
        let baseline_px = baseline.round();
        for ch in text.chars().map(sanitize) {
            if let Some(p) = prev {
                pen += self.kern(kind, px, p, ch);
            }
            let g = self.glyph(kind, px, ch);
            let m = g.metrics;
            if m.width > 0 && m.height > 0 {
                let gx = (pen + m.xmin as f32).round() as i32;
                let gy = baseline_px as i32 - m.ymin - m.height as i32;
                blit_coverage_cols(
                    pm.data_mut(),
                    pw,
                    ph,
                    &g.coverage,
                    m.width,
                    m.height,
                    gx,
                    gy,
                    &cols,
                    cx0,
                    cx1,
                );
            }
            pen += m.advance_width;
            prev = Some(ch);
        }
        pen - x
    }

    /// ChatGPT-style shimmering status text: a soft Gaussian highlight band sweeps left→right
    /// across the glyphs every [`SHIMMER_PERIOD_MS`], blending each pixel from the muted silver
    /// `base` to the bright `peak` color. `scale` is the DPI factor (band width ≈ 42 logical px).
    pub fn draw_shimmer_text(
        &self,
        pm: &mut Pixmap,
        kind: FontKind,
        px: f32,
        text: &str,
        x: f32,
        baseline: f32,
        tick_ms: u64,
        scale: f32,
        base: Rgba,
        peak: Rgba,
        clip_x1: f32,
    ) -> f32 {
        let tw = self.measure(kind, px, text).min((clip_x1 - x).max(0.0));
        let center = shimmer_center(x, tw, tick_ms, scale);
        let band = 42.0 * scale;
        let color_at = |cx: f32| {
            let d = (cx - center) / band;
            base.mix(peak, (-d * d).exp())
        };
        self.draw_column_colored(pm, kind, px, text, x, baseline, &color_at, 0.0, clip_x1)
    }

    /// Draws text at baseline with no extra clipping.
    pub fn draw(
        &self,
        pm: &mut Pixmap,
        kind: FontKind,
        px: f32,
        text: &str,
        x: f32,
        baseline: f32,
        color: Rgba,
    ) -> f32 {
        self.draw_clipped(pm, kind, px, text, x, baseline, color, 0.0, f32::MAX)
    }

    /// Draws a single line vertically centered (optically, on cap height) at `cy`.
    pub fn draw_centered_v(
        &self,
        pm: &mut Pixmap,
        kind: FontKind,
        px: f32,
        text: &str,
        x: f32,
        cy: f32,
        color: Rgba,
    ) -> f32 {
        let baseline = cy + self.cap_height(kind, px) * 0.5;
        self.draw(pm, kind, px, text, x, baseline, color)
    }
}

fn is_synthesized(ch: char) -> bool {
    matches!(
        ch,
        '↵' | '⏎' | '✓' | '✔' | '✅' | WS_MARKER | ESCAPE_INTRODUCER
    )
}

/// Vector-rasterizes symbols that none of the embedded fonts contain (return key, check mark),
/// so labels like `Allow ↵` or `Typing "…" ↵` never show tofu boxes.
fn synthesize(ch: char, px: f32, bold: bool) -> Option<Glyph> {
    if !is_synthesized(ch) {
        return None;
    }
    let w = (px * 0.66).ceil().max(4.0);
    let h = (px * 0.62).ceil().max(4.0);
    let mut pm = Pixmap::new(w as u32, h as u32)?;
    let sw = (px * if bold { 0.11 } else { 0.085 }).max(1.0);
    let m = sw * 0.75;
    let mut pb = tiny_skia::PathBuilder::new();
    match ch {
        WS_MARKER => {
            // Open box `␣`: a bracket sitting on the baseline, visually unlike any punctuation.
            pb.move_to(m, h * 0.45);
            pb.line_to(m, h - m);
            pb.line_to(w - m, h - m);
            pb.line_to(w - m, h * 0.45);
        }
        ESCAPE_INTRODUCER => {
            // Slashed box: unlike `␣`, the replacement box (no slash) and any punctuation.
            pb.move_to(m, m);
            pb.line_to(w - m, m);
            pb.line_to(w - m, h - m);
            pb.line_to(m, h - m);
            pb.close();
            pb.move_to(m, h - m);
            pb.line_to(w - m, m);
        }
        '↵' | '⏎' => {
            let hs = (h * 0.30).max(1.5);
            let ym = h - m - hs;
            pb.move_to(w - m, m);
            pb.line_to(w - m, ym);
            pb.line_to(m, ym);
            pb.move_to(m + hs, ym - hs);
            pb.line_to(m, ym);
            pb.line_to(m + hs, ym + hs);
        }
        _ => {
            pb.move_to(m, h * 0.55);
            pb.line_to(w * 0.38, h - m);
            pb.line_to(w - m, m);
        }
    }
    let path = pb.finish()?;
    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(255, 255, 255, 255);
    paint.anti_alias = true;
    let stroke = tiny_skia::Stroke {
        width: sw,
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..tiny_skia::Stroke::default()
    };
    pm.stroke_path(
        &path,
        &paint,
        &stroke,
        tiny_skia::Transform::identity(),
        None,
    );
    let coverage: Vec<u8> = pm.pixels().iter().map(|p| p.alpha()).collect();
    let metrics = Metrics {
        xmin: (px * 0.06).round() as i32,
        ymin: 0,
        width: w as usize,
        height: h as usize,
        advance_width: w + px * 0.14,
        ..Metrics::default()
    };
    Some(Glyph { metrics, coverage })
}

/// Renders a crisp, minimal rounded replacement box for characters missing from the embedded
/// font set (e.g. CJK or emoji) so text typed in the composer stays visibly represented.
fn synthesize_replacement_glyph(px: f32, bold: bool) -> Option<Glyph> {
    let w = (px * 0.56).ceil().max(4.0);
    let h = (px * 0.72).ceil().max(5.0);
    let mut pm = Pixmap::new(w as u32, h as u32)?;
    let sw = (px * if bold { 0.11 } else { 0.09 }).max(1.0);
    let pad = sw * 0.7;
    let rw = (w - pad * 2.0).max(1.0);
    let rh = (h - pad * 2.0).max(1.0);
    let r = (px * 0.10).min(rw * 0.35).min(rh * 0.35);
    let path = crate::draw::rounded_rect(pad, pad, rw, rh, r)?;
    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(255, 255, 255, 255);
    paint.anti_alias = true;
    let stroke = tiny_skia::Stroke {
        width: sw,
        ..tiny_skia::Stroke::default()
    };
    pm.stroke_path(
        &path,
        &paint,
        &stroke,
        tiny_skia::Transform::identity(),
        None,
    );
    let coverage: Vec<u8> = pm.pixels().iter().map(|p| p.alpha()).collect();
    let metrics = Metrics {
        xmin: (px * 0.08).round() as i32,
        ymin: 0,
        width: w as usize,
        height: h as usize,
        advance_width: w + px * 0.16,
        ..Metrics::default()
    };
    Some(Glyph { metrics, coverage })
}

/// Composites a glyph coverage mask in `color` (straight alpha) into premultiplied RGBA pixels.
#[inline]
fn blit_coverage(
    data: &mut [u8],
    pw: i32,
    ph: i32,
    coverage: &[u8],
    gw: usize,
    gh: usize,
    gx: i32,
    gy: i32,
    color: Rgba,
    clip_x0: i32,
    clip_x1: i32,
) {
    let x_start = gx.max(clip_x0).max(0);
    let x_end = (gx + gw as i32).min(clip_x1).min(pw);
    let y_start = gy.max(0);
    let y_end = (gy + gh as i32).min(ph);
    if x_start >= x_end || y_start >= y_end {
        return;
    }
    // Pixmaps are rendered in BGRA memory order (see `Rgba::to_color`).
    let [c0, c1, c2] = color.pixel_channels();
    let (c0, c1, c2, sa) = (c0 as u32, c1 as u32, c2 as u32, color.a as u32);
    for y in y_start..y_end {
        let row = (y - gy) as usize * gw;
        let drow = (y * pw) as usize * 4;
        for x in x_start..x_end {
            let cov = coverage[row + (x - gx) as usize] as u32;
            if cov == 0 {
                continue;
            }
            // Effective source alpha (0..=255) = color alpha × coverage.
            let a = (sa * cov + 127) / 255;
            if a == 0 {
                continue;
            }
            let inv = 255 - a;
            let i = drow + x as usize * 4;
            let d = &mut data[i..i + 4];
            d[0] = ((c0 * a + d[0] as u32 * inv + 127) / 255) as u8;
            d[1] = ((c1 * a + d[1] as u32 * inv + 127) / 255) as u8;
            d[2] = ((c2 * a + d[2] as u32 * inv + 127) / 255) as u8;
            d[3] = ((a * 255 + d[3] as u32 * inv + 127) / 255) as u8;
        }
    }
}

/// Like [`blit_coverage`] but with a per-column straight-alpha color (`cols[x - col0]`).
#[inline]
fn blit_coverage_cols(
    data: &mut [u8],
    pw: i32,
    ph: i32,
    coverage: &[u8],
    gw: usize,
    gh: usize,
    gx: i32,
    gy: i32,
    cols: &[Rgba],
    col0: i32,
    col1: i32,
) {
    let x_start = gx.max(col0).max(0);
    let x_end = (gx + gw as i32).min(col1).min(pw);
    let y_start = gy.max(0);
    let y_end = (gy + gh as i32).min(ph);
    if x_start >= x_end || y_start >= y_end {
        return;
    }
    for y in y_start..y_end {
        let row = (y - gy) as usize * gw;
        let drow = (y * pw) as usize * 4;
        for x in x_start..x_end {
            let cov = coverage[row + (x - gx) as usize] as u32;
            if cov == 0 {
                continue;
            }
            let color = cols[(x - col0) as usize];
            let a = (color.a as u32 * cov + 127) / 255;
            if a == 0 {
                continue;
            }
            let [c0, c1, c2] = color.pixel_channels();
            let inv = 255 - a;
            let i = drow + x as usize * 4;
            let d = &mut data[i..i + 4];
            d[0] = ((c0 as u32 * a + d[0] as u32 * inv + 127) / 255) as u8;
            d[1] = ((c1 as u32 * a + d[1] as u32 * inv + 127) / 255) as u8;
            d[2] = ((c2 as u32 * a + d[2] as u32 * inv + 127) / 255) as u8;
            d[3] = ((a * 255 + d[3] as u32 * inv + 127) / 255) as u8;
        }
    }
}
