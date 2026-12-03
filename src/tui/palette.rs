//! The exact Freehand palettes and the meter's colour maths, ported from
//! `FreeHand-ref/src/freehand/style.py` and `meter.py`: two palettes (dark/light) with the
//! logo's sunset spectrum as s1..s8, plus blend/tint/ramp/shimmer and the footer context bar.

use ratatui::style::Color;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Dark,
    Light,
}

#[derive(Debug, Clone)]
pub struct Palette {
    pub kind: Kind,
    pub accent: String,
    pub text: String,
    pub dim: String,
    pub rule: String,
    pub ok: String,
    pub err: String,
    pub warn: String,
    pub code: String,
    pub shell: String,
    pub str_: String,
    pub num: String,
    pub add_bg: String,
    pub del_bg: String,
    pub add: String,
    pub del: String,
    pub band: String,
    pub stops: [String; 8],
}

fn hex(c: &str) -> Color {
    let r = u8::from_str_radix(&c[1..3], 16).unwrap_or(0);
    let g = u8::from_str_radix(&c[3..5], 16).unwrap_or(0);
    let b = u8::from_str_radix(&c[5..7], 16).unwrap_or(0);
    Color::Rgb(r, g, b)
}

impl Palette {
    pub fn color(&self, role: &str) -> Color {
        hex(self.hex(role))
    }
    pub fn hex(&self, role: &str) -> &str {
        match role {
            "accent" => &self.accent,
            "text" => &self.text,
            "dim" => &self.dim,
            "rule" => &self.rule,
            "ok" => &self.ok,
            "err" => &self.err,
            "warn" => &self.warn,
            "code" => &self.code,
            "shell" => &self.shell,
            "str" => &self.str_,
            "num" => &self.num,
            "add_bg" => &self.add_bg,
            "del_bg" => &self.del_bg,
            "add" => &self.add,
            "del" => &self.del,
            "band" => &self.band,
            _ => &self.text,
        }
    }
    pub fn spectrum(&self) -> [&str; 8] {
        [
            &self.stops[0],
            &self.stops[1],
            &self.stops[2],
            &self.stops[3],
            &self.stops[4],
            &self.stops[5],
            &self.stops[6],
            &self.stops[7],
        ]
    }
    pub fn is_dark(&self) -> bool {
        matches!(self.kind, Kind::Dark)
    }
    /// What a flash of light heads for: white on a dark terminal, the text colour on a light one.
    pub fn hot(&self) -> &str {
        if self.is_dark() {
            "#ffffff"
        } else {
            &self.text
        }
    }
}

fn build(kind: Kind) -> Palette {
    let (roles, stops): ([(&str, &str); 16], [&str; 8]) = match kind {
        Kind::Dark => (
            [
                ("accent", "#A48BFF"),
                ("text", "#F5F5F2"),
                ("dim", "#9C9CA1"),
                ("rule", "#55555C"),
                ("ok", "#5CC98B"),
                ("err", "#FF6B6B"),
                ("warn", "#F2B84B"),
                ("code", "#8FB6FF"),
                ("shell", "#FF4D8D"),
                ("str", "#9AD9AE"),
                ("num", "#EDC27A"),
                ("add_bg", "#14361F"),
                ("del_bg", "#451A20"),
                ("add", "#7EE2A8"),
                ("del", "#FFA8B4"),
                ("band", "#26262B"),
            ],
            [
                "#FFC42E", "#FF8A2A", "#FF4A4A", "#FF4D8D", "#D43DD0", "#7A4DFF", "#3A78FF",
                "#22C3F3",
            ],
        ),
        Kind::Light => (
            [
                ("accent", "#6B3FF2"),
                ("text", "#0B0B0C"),
                ("dim", "#66666B"),
                ("rule", "#B4B4AE"),
                ("ok", "#1A7F37"),
                ("err", "#CF222E"),
                ("warn", "#8F5F00"),
                ("code", "#2A5FD1"),
                ("shell", "#D92A5E"),
                ("str", "#22723F"),
                ("num", "#8A5300"),
                ("add_bg", "#DCF3E0"),
                ("del_bg", "#FBE2E0"),
                ("add", "#1A7F37"),
                ("del", "#CF222E"),
                ("band", "#E9E9E4"),
            ],
            [
                "#D49400", "#E86A0C", "#EC3B3B", "#EC3A7C", "#C232BE", "#6B3FF2", "#2F6BF0",
                "#0FA3D6",
            ],
        ),
    };
    let get = |name: &str| {
        roles
            .iter()
            .find(|(n, _)| *n == name)
            .unwrap()
            .1
            .to_string()
    };
    Palette {
        kind,
        accent: get("accent"),
        text: get("text"),
        dim: get("dim"),
        rule: get("rule"),
        ok: get("ok"),
        err: get("err"),
        warn: get("warn"),
        code: get("code"),
        shell: get("shell"),
        str_: get("str"),
        num: get("num"),
        add_bg: get("add_bg"),
        del_bg: get("del_bg"),
        add: get("add"),
        del: get("del"),
        band: get("band"),
        stops: stops.map(str::to_string),
    }
}

pub fn dark() -> Palette {
    build(Kind::Dark)
}
pub fn light() -> Palette {
    build(Kind::Light)
}

// ---- meter.py colour maths --------------------------------------------------------------------------------- //

fn rgb(c: &str) -> (u8, u8, u8) {
    (
        u8::from_str_radix(&c[1..3], 16).unwrap_or(0),
        u8::from_str_radix(&c[3..5], 16).unwrap_or(0),
        u8::from_str_radix(&c[5..7], 16).unwrap_or(0),
    )
}

pub fn blend(a: &str, b: &str, t: f64) -> String {
    let t = t.clamp(0.0, 1.0);
    let (ar, ag, ab) = rgb(a);
    let (br, bg, bb) = rgb(b);
    let mix = |u: u8, v: u8| (u as f64 + (v as f64 - u as f64) * t).round() as u8;
    format!("#{:02x}{:02x}{:02x}", mix(ar, br), mix(ag, bg), mix(ab, bb))
}

fn oklch(c: &str) -> (f64, f64, f64) {
    let lin = |v: f64| {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let (r8, g8, b8) = rgb(c);
    let (r, g, b) = (
        lin(r8 as f64 / 255.0),
        lin(g8 as f64 / 255.0),
        lin(b8 as f64 / 255.0),
    );
    let cbrt = |x: f64| x.cbrt();
    let l = cbrt(0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b);
    let m = cbrt(0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b);
    let s = cbrt(0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b);
    let ll = 0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s;
    let a = 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s;
    let bb = 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s;
    (ll, a.hypot(bb), bb.atan2(a))
}

fn hex_oklch(l: f64, c: f64, h: f64) -> Option<String> {
    let (a, b) = (c * h.cos(), c * h.sin());
    let cube = |x: f64| x.powi(3);
    let lp = cube(l + 0.3963377774 * a + 0.2158037573 * b);
    let mp = cube(l - 0.1055613458 * a - 0.0638541728 * b);
    let sp = cube(l - 0.0894841775 * a - 1.2914855480 * b);
    let rgbv = (
        4.0767416621 * lp - 3.3077115913 * mp + 0.2309699292 * sp,
        -1.2684380046 * lp + 2.6097574011 * mp - 0.3413193965 * sp,
        -0.0041960863 * lp - 0.7034186147 * mp + 1.7076147010 * sp,
    );
    if rgbv.0 < -1e-4
        || rgbv.0 > 1.0 + 1e-4
        || rgbv.1 < -1e-4
        || rgbv.1 > 1.0 + 1e-4
        || rgbv.2 < -1e-4
        || rgbv.2 > 1.0 + 1e-4
    {
        return None;
    }
    let enc = |v: f64| {
        let v = v.clamp(0.0, 1.0);
        (255.0
            * (if v <= 0.0031308 {
                12.92 * v
            } else {
                1.055 * v.max(0.0).powf(1.0 / 2.4) - 0.055
            }))
        .round() as u8
    };
    Some(format!(
        "#{:02x}{:02x}{:02x}",
        enc(rgbv.0),
        enc(rgbv.1),
        enc(rgbv.2)
    ))
}

/// From grey (lightness only) toward colour along its own hue: the breathing working dot.
pub fn tint(grey: &str, colour: &str, t: f64, lift: f64) -> String {
    let t = t.clamp(0.0, 1.0);
    let l0 = oklch(grey).0;
    let (l1, c1, h) = oklch(colour);
    let l = l0 + (l1 + lift - l0) * t;
    let mut c = c1 * t;
    while c > 0.0 && hex_oklch(l, c, h).is_none() {
        c -= 0.005;
    }
    hex_oklch(l, c.max(0.0), h).unwrap_or_else(|| blend(grey, colour, t))
}

/// The colour at t (0..1) along the spectrum stops.
pub fn ramp(stops: &[&str; 8], t: f64) -> String {
    let t = t.clamp(0.0, 1.0) * 7.0;
    let i = (t as usize).min(6);
    blend(stops[i], stops[i + 1], t - i as f64)
}

pub const SWEEP: f64 = 3.0;
pub const BREATH: f64 = 2.6;

/// Per-letter colours with a band of light sweeping along them: shimmer for the working status.
pub fn shimmer(n: usize, secs: f64, p: &Palette) -> Vec<String> {
    let peak = p.hot();
    let period = SWEEP.max((n + 8) as f64 / 9.0);
    let centre = ((secs % period) / period) * (n + 8) as f64 - 4.0;
    (0..n)
        .map(|i| {
            let lit = (1.0 - (i as f64 - centre).abs() / 5.0).max(0.0).powf(1.2);
            blend(&p.dim, peak, 0.9 * lit)
        })
        .collect()
}

pub const PARTS: [char; 9] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];

/// How many cells the footer's bar gets in a footer this wide (0: no room).
pub fn bar_width(columns: u16) -> usize {
    if columns < 72 {
        0
    } else if columns < 90 {
        12
    } else if columns < 100 {
        16
    } else if columns < 140 {
        24
    } else {
        32
    }
}

/// One cell of the footer's context bar: filled accent or empty rule track, eighth-cell edges.
pub struct BarCell {
    pub ch: char,
    pub fg: String,
    pub bg: Option<String>,
}

pub fn bar(pct: f64, n: usize, p: &Palette) -> Vec<BarCell> {
    // the footer's resting bar is a thin line ending on a whole cell, drawn with box-drawing dashes
    let ke = pct / 100.0 * n as f64;
    let ek = (ke as usize).min(n.saturating_sub(1));
    let fr = ke - ke.floor();
    let last = if fr >= 0.5 || ke >= n as f64 {
        ek as i64
    } else {
        ek as i64 - 1
    }
    .max(if pct >= 0.5 { 0 } else { -1 });
    (0..n)
        .map(|k| {
            if (k as i64) <= last {
                BarCell {
                    ch: '━',
                    fg: p.accent.to_lowercase(),
                    bg: None,
                }
            } else {
                BarCell {
                    ch: '━',
                    fg: p.rule.clone(),
                    bg: None,
                }
            }
        })
        .collect()
}

/// The duration format the activity line uses: 4s, then 1:23, then 1:23:45.
pub fn duration(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s < 10 {
        format!("{}s", s)
    } else if s < 3600 {
        format!("{}:{:02}", s / 60, s % 60)
    } else {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    }
}

pub fn kfmt(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1000 {
        format!("{:.1}K", n as f64 / 1000.0)
    } else {
        format!("{n}")
    }
}
