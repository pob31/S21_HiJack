//! How a parameter's value is typed by an operator: what kind of value a
//! parameter holds, the range it may take, the text an entry box starts
//! from, and reading that text back into a value.
//!
//! The display side (`sidecar_display::format_value`) is written for a
//! 7-character strip and rounds hard: a 0.5 ms attack reads "0.00". The text
//! here keeps the value's precision, so opening an entry and confirming it
//! unchanged never alters what is stored.

use super::parameter::{FADER_INF_DB, ParameterPath, ParameterValue, parse_finite_f32};

/// The variant of [`ParameterValue`] a parameter holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueKind {
    Float,
    Int,
    Bool,
    Text,
}

impl ValueKind {
    /// The kind of an existing value.
    pub fn of(value: &ParameterValue) -> Self {
        match value {
            ParameterValue::Float(_) => ValueKind::Float,
            ParameterValue::Int(_) => ValueKind::Int,
            ParameterValue::Bool(_) => ValueKind::Bool,
            ParameterValue::String(_) => ValueKind::Text,
        }
    }
}

/// How a float parameter reads: decides the unit an entry shows and accepts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FloatFamily {
    /// Fader-driven level in dB, with "-inf" at the bottom.
    Level,
    /// Gain or threshold in dB.
    Db,
    /// Pan or balance: L100 … C … R100.
    Pan,
    /// Frequency in Hz or kHz.
    Frequency,
    /// Time in seconds, shown in ms below a second.
    Time,
    /// A bare number.
    Plain,
}

impl ParameterPath {
    /// The kind of value this parameter holds, as the inbound decoders
    /// produce it (`osc::parse` for GP OSC, `osc::ipad_parse` for the iPad
    /// protocol). Sends go out in whatever variant is stored, so an edited
    /// value must keep this kind: a `1` typed for a float parameter is
    /// `Float(1.0)`, not `Int(1)`.
    ///
    /// A value already stored or mirrored is the better guide where there is
    /// one; this is for a cell that has neither.
    pub fn value_kind(&self) -> ValueKind {
        use ParameterPath as P;
        match self {
            P::Name => ValueKind::Text,
            P::Mute
            | P::Solo
            | P::GainTracking
            | P::DelayEnabled
            | P::DigitubeEnabled
            | P::EqEnabled
            | P::HighpassEnabled
            | P::LowpassEnabled
            | P::EqBandDynEnabled(_)
            | P::Dyn1Enabled
            | P::Dyn1Listen(_)
            | P::Dyn2Enabled
            | P::Dyn2Listen
            | P::Dyn2KeySolo
            | P::SendEnabled(_)
            | P::GroupSendOn(_)
            | P::MasterBusOn
            | P::InsertAEnabled
            | P::InsertBEnabled
            | P::MatrixSendOn(_)
            | P::GeqEnabled
            | P::Phantom => ValueKind::Bool,
            P::Polarity
            | P::DigitubeBias
            | P::Dyn1Mode
            | P::Dyn1Knee(_)
            | P::Dyn2Mode
            | P::Dyn2Knee
            | P::EqBandCurve(_)
            | P::EqBandDynOverUnder(_)
            | P::Dyn1MultibandDeesser
            | P::StereoMode
            | P::MainAltIn
            | P::CgLevel
            | P::CgMute => ValueKind::Int,
            _ => ValueKind::Float,
        }
    }

    /// A parameter's range as the S-series GP OSC documents it
    /// (Documentation/PRD.md §3.1.3). `None` where there's no documented
    /// range. Fader levels and the pan family are not here: see
    /// [`Self::value_range`].
    pub fn documented_range(&self) -> Option<(f32, f32)> {
        use ParameterPath as P;
        Some(match self {
            P::Trim => (-40.0, 40.0),
            P::DelayTime => (0.0, 0.682),
            P::DigitubeDrive => (0.1, 50.0),
            P::DigitubeBias => (0.0, 6.0),
            P::Polarity => (0.0, 3.0),
            P::HighpassFrequency
            | P::LowpassFrequency
            | P::EqBandFrequency(_)
            | P::Dyn1CrossoverHigh
            | P::Dyn1CrossoverLow
            | P::Dyn2Highpass
            | P::Dyn2Lowpass => (20.0, 20_000.0),
            P::EqBandGain(_) => (-18.0, 18.0),
            P::EqBandQ(_) => (0.1, 20.0),
            P::EqBandDynThreshold(_) | P::Dyn1Threshold(_) | P::Dyn2Threshold => (-60.0, 0.0),
            P::EqBandDynRatio(_) => (1.0, 10.0),
            P::Dyn1Ratio(_) | P::Dyn2Ratio => (1.0, 50.0),
            P::EqBandDynAttack(_) | P::Dyn1Attack(_) | P::Dyn2Attack => (0.0005, 0.1),
            P::EqBandDynRelease(_) => (0.01, 10.0),
            P::Dyn1Release(_) | P::Dyn2Release => (0.005, 5.0),
            P::Dyn1Gain(_) | P::Dyn2Gain => (0.0, 40.0),
            P::Dyn2Range => (-90.0, 0.0),
            P::Dyn2Hold => (0.002, 2.0),
            P::Dyn1Knee(_) | P::Dyn2Knee => (0.0, 2.0),
            P::Dyn1Mode => (0.0, 1.0),
            P::Dyn2Mode => (0.0, 2.0),
            P::GeqBandGain(_) => (-12.0, 12.0),
            _ => return None,
        })
    }

    /// The range that holds on every console family: ±1 for the pan family,
    /// off to +10 dB (the top of the fader) for fader-driven levels held as
    /// floats.
    pub fn universal_range(&self) -> Option<(f32, f32)> {
        use ParameterPath as P;
        match self {
            P::Pan | P::SendPan(_) | P::Balance | P::Width => Some((-1.0, 1.0)),
            p if p.is_fader_level() && p.value_kind() == ValueKind::Float => {
                Some((FADER_INF_DB, 10.0))
            }
            _ => None,
        }
    }

    /// The range a hand-entered value is kept within on an S-series desk:
    /// [`Self::universal_range`], else [`Self::documented_range`].
    pub fn value_range(&self) -> Option<(f32, f32)> {
        self.universal_range().or_else(|| self.documented_range())
    }

    fn float_family(&self) -> FloatFamily {
        use ParameterPath as P;
        match self {
            p if p.is_fader_level() => FloatFamily::Level,
            P::AnalogGain
            | P::Trim
            | P::EqBandGain(_)
            | P::GeqBandGain(_)
            | P::Dyn1Gain(_)
            | P::Dyn2Gain
            | P::Dyn1Threshold(_)
            | P::Dyn2Threshold
            | P::Dyn2Range
            | P::EqBandDynThreshold(_) => FloatFamily::Db,
            P::Pan | P::SendPan(_) | P::Balance => FloatFamily::Pan,
            P::HighpassFrequency
            | P::LowpassFrequency
            | P::EqBandFrequency(_)
            | P::Dyn1CrossoverHigh
            | P::Dyn1CrossoverLow
            | P::Dyn2Highpass
            | P::Dyn2Lowpass => FloatFamily::Frequency,
            P::DelayTime
            | P::EqBandDynAttack(_)
            | P::EqBandDynRelease(_)
            | P::Dyn1Attack(_)
            | P::Dyn1Release(_)
            | P::Dyn2Attack
            | P::Dyn2Release
            | P::Dyn2Hold => FloatFamily::Time,
            _ => FloatFamily::Plain,
        }
    }

    /// What to type for this parameter, shown as the entry's hint.
    pub fn entry_hint(&self, kind: ValueKind) -> &'static str {
        match kind {
            ValueKind::Text => "text",
            ValueKind::Bool => "on / off",
            ValueKind::Int => "whole number",
            ValueKind::Float => match self.float_family() {
                FloatFamily::Level => "dB, or -inf",
                FloatFamily::Db => "dB",
                FloatFamily::Pan => "L100 … C … R100",
                FloatFamily::Frequency => "Hz, or 2.5k",
                FloatFamily::Time => "ms, or 1.5 s",
                FloatFamily::Plain => "number",
            },
        }
    }
}

/// A float as short as it can be written without losing any of it.
fn number(v: f32) -> String {
    // `Display` for `f32` is the shortest text that reads back to the same
    // value. A negative zero would read "-0".
    if v == 0.0 { "0".into() } else { v.to_string() }
}

/// The text an entry box starts from for `value`: the unit an operator
/// expects, at the value's full precision. [`parse_value_text`] reads it
/// back to the same value (pan to a tenth of a percent).
pub fn edit_text(path: &ParameterPath, value: &ParameterValue) -> String {
    match value {
        ParameterValue::String(s) => s.clone(),
        ParameterValue::Bool(b) => if *b { "on" } else { "off" }.into(),
        ParameterValue::Int(i) => i.to_string(),
        ParameterValue::Float(v) if !v.is_finite() => String::new(),
        ParameterValue::Float(v) => {
            let v = *v;
            match path.float_family() {
                // The fader's bottom detent is −150 dB on the wire; anything
                // that far down reads as off.
                FloatFamily::Level if v <= -140.0 => "-inf".into(),
                FloatFamily::Level | FloatFamily::Db => format!("{} dB", number(v)),
                FloatFamily::Pan => {
                    let pct = (v * 1000.0).round() / 10.0;
                    if pct == 0.0 {
                        "C".into()
                    } else if pct < 0.0 {
                        format!("L{}", number(-pct))
                    } else {
                        format!("R{}", number(pct))
                    }
                }
                FloatFamily::Frequency if v >= 1000.0 => format!("{}k", number(v / 1000.0)),
                FloatFamily::Frequency => format!("{}Hz", number(v)),
                FloatFamily::Time if v.abs() < 1.0 => format!("{} ms", number(v * 1000.0)),
                FloatFamily::Time => format!("{} s", number(v)),
                FloatFamily::Plain => number(v),
            }
        }
    }
}

/// Read operator text into a value of `kind` for `path`. The variant is
/// always `kind`'s, whatever the text looks like. Floats and ints are kept
/// within `range` when one is given.
///
/// Accepts what the app shows (`-3.5 dB`, `-inf`, `80Hz`, `2.5k`, `C`,
/// `L30`, `R100`, `0.5 ms`) and plain numbers. A plain number is in the
/// parameter's own unit: dB, Hz, ms, or −1…1 for pan (a plain pan
/// number beyond ±1 is taken as a percentage, so `-30` is L30). A plain time
/// is in ms, as the entry shows it and its hint says; one outside the range is
/// refused rather than brought into it, as seconds may have been meant.
pub fn parse_value_text(
    path: &ParameterPath,
    text: &str,
    kind: ValueKind,
    range: Option<(f32, f32)>,
) -> Result<ParameterValue, String> {
    let trimmed = text.trim();
    match kind {
        ValueKind::Text => Ok(ParameterValue::String(trimmed.to_string())),
        ValueKind::Bool => match trimmed.to_ascii_lowercase().as_str() {
            "on" | "true" | "yes" | "1" => Ok(ParameterValue::Bool(true)),
            "off" | "false" | "no" | "0" => Ok(ParameterValue::Bool(false)),
            _ => Err("Type on or off".into()),
        },
        ValueKind::Int => {
            let i: i32 = trimmed
                .strip_prefix('+')
                .unwrap_or(trimmed)
                .parse()
                .map_err(|_| "Type a whole number".to_string())?;
            Ok(ParameterValue::Int(match range {
                Some((lo, hi)) => i.clamp(lo as i32, hi as i32),
                None => i,
            }))
        }
        ValueKind::Float => {
            let v = parse_float_text(path, trimmed)?;
            if let Some((lo, hi)) = range
                && path.float_family() == FloatFamily::Time
                && !trimmed.ends_with(['s', 'S'])
                && !(lo..=hi).contains(&v)
            {
                let text = |secs| edit_text(path, &ParameterValue::Float(secs));
                return Err(format!("Type {} to {}, with the unit", text(lo), text(hi)));
            }
            Ok(ParameterValue::Float(match range {
                Some((lo, hi)) => v.clamp(lo, hi),
                None => v,
            }))
        }
    }
}

/// `value` in the kind `path` holds, for one stored in another: macro steps
/// typed as whole numbers used to be stored as `Int` on a fader. `None` for
/// text where the parameter holds a number or a switch.
pub fn coerce_kind(path: &ParameterPath, value: &ParameterValue) -> Option<ParameterValue> {
    use ParameterValue as V;
    Some(match (path.value_kind(), value) {
        (ValueKind::Text, V::String(_)) => value.clone(),
        (_, V::String(_)) => return None,
        (ValueKind::Float, V::Int(i)) => V::Float(*i as f32),
        (ValueKind::Int, V::Float(f)) if f.fract() == 0.0 => V::Int(*f as i32),
        (ValueKind::Bool, V::Int(i)) => V::Bool(*i != 0),
        (ValueKind::Bool, V::Float(f)) => V::Bool(*f != 0.0),
        _ => value.clone(),
    })
}

/// The float behind `text` for `path`, before any range is applied.
fn parse_float_text(path: &ParameterPath, text: &str) -> Result<f32, String> {
    // Units are matched without case or inner spaces: "2.5 K", "-3 DB".
    let t: String = text
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    // A typed minus sign is often the typographic one.
    let t = t.replace(['\u{2212}', '\u{2013}'], "-");
    if t.is_empty() {
        return Err("Type a value".into());
    }
    let family = path.float_family();
    let num = |s: &str, hint: &str| parse_finite_f32(s).ok_or_else(|| hint.to_string());

    match family {
        FloatFamily::Level | FloatFamily::Db => {
            if family == FloatFamily::Level && matches!(t.as_str(), "-inf" | "-∞" | "off") {
                return Ok(FADER_INF_DB);
            }
            let hint = if family == FloatFamily::Level {
                "Type a level in dB, or -inf"
            } else {
                "Type a value in dB"
            };
            num(t.strip_suffix("db").unwrap_or(&t), hint)
        }
        FloatFamily::Pan => {
            let hint = "Type L100 to R100, or C";
            match t.as_str() {
                "c" | "center" | "centre" => return Ok(0.0),
                _ => {}
            }
            if let Some(rest) = t.strip_prefix('l') {
                return Ok(-num(rest, hint)?.abs() / 100.0);
            }
            if let Some(rest) = t.strip_prefix('r') {
                return Ok(num(rest, hint)?.abs() / 100.0);
            }
            let v = num(&t, hint)?;
            Ok(if v.abs() > 1.0 { v / 100.0 } else { v })
        }
        FloatFamily::Frequency => {
            let hint = "Type a frequency, e.g. 80 or 2.5k";
            if let Some(rest) = t.strip_suffix("khz").or_else(|| t.strip_suffix('k')) {
                return Ok(num(rest, hint)? * 1000.0);
            }
            num(t.strip_suffix("hz").unwrap_or(&t), hint)
        }
        FloatFamily::Time => {
            let hint = "Type a time, e.g. 5 ms or 1.5 s";
            if let Some(rest) = t.strip_suffix("ms") {
                return Ok(num(rest, hint)? / 1000.0);
            }
            if let Some(rest) = t.strip_suffix('s') {
                return num(rest, hint);
            }
            Ok(num(&t, hint)? / 1000.0)
        }
        FloatFamily::Plain => num(&t, "Type a number"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::parameter::ParameterPath as P;

    fn float(path: &P, text: &str) -> f32 {
        match parse_value_text(path, text, ValueKind::Float, path.value_range()) {
            Ok(ParameterValue::Float(v)) => v,
            other => panic!("{text:?} for {path:?} gave {other:?}"),
        }
    }

    /// Sends go out in the stored variant, so text must never change it.
    #[test]
    fn the_kind_decides_the_variant_not_the_text() {
        assert_eq!(
            parse_value_text(&P::Fader, "1", ValueKind::Float, None),
            Ok(ParameterValue::Float(1.0))
        );
        assert_eq!(
            parse_value_text(&P::Polarity, "2", ValueKind::Int, None),
            Ok(ParameterValue::Int(2))
        );
        assert_eq!(
            parse_value_text(&P::Name, "1", ValueKind::Text, None),
            Ok(ParameterValue::String("1".into()))
        );
        assert_eq!(
            parse_value_text(&P::Mute, "1", ValueKind::Bool, None),
            Ok(ParameterValue::Bool(true))
        );
        // A float is not a whole number, and a word is not a level.
        assert!(parse_value_text(&P::Polarity, "1.5", ValueKind::Int, None).is_err());
        assert!(parse_value_text(&P::Fader, "loud", ValueKind::Float, None).is_err());
        assert!(parse_value_text(&P::Fader, "", ValueKind::Float, None).is_err());
        assert!(parse_value_text(&P::Fader, "nan", ValueKind::Float, None).is_err());
        assert!(parse_value_text(&P::Mute, "maybe", ValueKind::Bool, None).is_err());
    }

    #[test]
    fn reads_what_the_app_shows() {
        assert_eq!(float(&P::Fader, "-3.5 dB"), -3.5);
        assert_eq!(float(&P::Fader, "+5.0dB"), 5.0);
        assert_eq!(float(&P::Fader, "-inf"), FADER_INF_DB);
        assert_eq!(float(&P::SendLevel(2), "OFF"), FADER_INF_DB);
        assert_eq!(float(&P::Fader, "\u{2212}12"), -12.0);
        assert_eq!(float(&P::EqBandGain(1), "3 db"), 3.0);
        assert_eq!(float(&P::Pan, "C"), 0.0);
        assert_eq!(float(&P::Pan, "L30"), -0.3);
        assert_eq!(float(&P::SendPan(1), "r100"), 1.0);
        assert_eq!(float(&P::Pan, "-30"), -0.3);
        assert_eq!(float(&P::Pan, "0.5"), 0.5);
        assert_eq!(float(&P::HighpassFrequency, "80Hz"), 80.0);
        assert_eq!(float(&P::EqBandFrequency(2), "2.5k"), 2500.0);
        assert_eq!(float(&P::EqBandFrequency(2), "2.5 kHz"), 2500.0);
        assert_eq!(float(&P::EqBandFrequency(2), "440"), 440.0);
        assert_eq!(float(&P::Dyn1Attack(1), "5 ms"), 0.005);
        assert_eq!(float(&P::Dyn2Release, "1.5 s"), 1.5);
        assert_eq!(float(&P::Dyn2Release, "250"), 0.25);
        assert_eq!(float(&P::Dyn2Release, "0.25 s"), 0.25);
        // 2 ms is too short for a release: 2 s was meant, perhaps.
        assert!(
            parse_value_text(
                &P::Dyn2Release,
                "2",
                ValueKind::Float,
                P::Dyn2Release.value_range()
            )
            .is_err()
        );
        assert_eq!(float(&P::EqBandQ(1), "0.7"), 0.7);
        // "-inf" is a fader level, not a gain.
        assert!(parse_value_text(&P::EqBandGain(1), "-inf", ValueKind::Float, None).is_err());
    }

    #[test]
    fn values_are_kept_within_the_range() {
        assert_eq!(float(&P::Fader, "40"), 10.0);
        assert_eq!(float(&P::Fader, "-400"), FADER_INF_DB);
        assert_eq!(float(&P::Pan, "L250"), -1.0);
        assert_eq!(float(&P::EqBandGain(3), "30"), 18.0);
        assert_eq!(float(&P::HighpassFrequency, "5"), 20.0);
        assert_eq!(
            parse_value_text(&P::Polarity, "9", ValueKind::Int, P::Polarity.value_range()),
            Ok(ParameterValue::Int(3))
        );
        // No range given, no clamp: other console families.
        assert_eq!(
            parse_value_text(&P::EqBandGain(3), "30", ValueKind::Float, None),
            Ok(ParameterValue::Float(30.0))
        );
        assert_eq!(P::EqBandGain(3).universal_range(), None);
        assert_eq!(P::Fader.universal_range(), Some((FADER_INF_DB, 10.0)));
    }

    /// Opening an entry and confirming it unchanged must not alter the value.
    #[test]
    fn edit_text_reads_back_to_the_same_value() {
        let cases: &[(P, f32)] = &[
            (P::Fader, -3.5),
            (P::Fader, 0.0),
            (P::Fader, -10.3),
            (P::Fader, FADER_INF_DB),
            (P::SendLevel(4), 10.0),
            (P::AnalogGain, 42.5),
            (P::EqBandGain(2), -17.25),
            (P::HighpassFrequency, 80.0),
            (P::EqBandFrequency(1), 2500.0),
            (P::EqBandFrequency(1), 1234.5),
            (P::Dyn1Attack(1), 0.0005),
            (P::Dyn2Hold, 1.75),
            (P::DelayTime, 0.0123),
            (P::EqBandQ(3), 0.71),
            (P::Dyn1Ratio(1), 4.0),
            (P::Width, -0.25),
        ];
        for (path, v) in cases {
            let text = edit_text(path, &ParameterValue::Float(*v));
            let back = float(path, &text);
            assert!(
                (back - v).abs() <= v.abs() * 1e-6,
                "{path:?}: {v} -> {text:?} -> {back}"
            );
        }
        // Pan reads back to a tenth of a percent.
        for v in [-1.0_f32, -0.305, 0.0, 0.3, 1.0] {
            let text = edit_text(&P::Pan, &ParameterValue::Float(v));
            assert!(
                (float(&P::Pan, &text) - v).abs() < 0.0006,
                "{v} -> {text:?}"
            );
        }
        assert_eq!(edit_text(&P::Pan, &ParameterValue::Float(-0.3)), "L30");
        assert_eq!(edit_text(&P::Pan, &ParameterValue::Float(0.0)), "C");
        assert_eq!(edit_text(&P::Fader, &ParameterValue::Float(-150.0)), "-inf");
        assert_eq!(
            edit_text(&P::Dyn1Attack(1), &ParameterValue::Float(0.0005)),
            "0.5 ms"
        );
        assert_eq!(edit_text(&P::Mute, &ParameterValue::Bool(true)), "on");
        assert_eq!(edit_text(&P::Polarity, &ParameterValue::Int(2)), "2");
        assert_eq!(
            edit_text(&P::Name, &ParameterValue::String("Kick".into())),
            "Kick"
        );
    }

    /// The strip display rounds, but what it prints is still read correctly.
    #[test]
    fn reads_the_strip_display_form() {
        use crate::console::sidecar_display::format_value;
        for (path, v, tolerance) in [
            (P::Fader, -42.5, 0.05),
            (P::Fader, FADER_INF_DB, 0.0),
            (P::EqBandGain(1), 6.0, 0.05),
            (P::Pan, -0.3, 0.005),
            (P::Pan, 1.0, 0.005),
            (P::HighpassFrequency, 80.0, 0.5),
            (P::EqBandFrequency(2), 2500.0, 5.0),
        ] {
            let text = format_value(&path, v);
            assert!(
                (float(&path, &text) - v).abs() <= tolerance,
                "{path:?}: {v} -> {text:?}"
            );
        }
    }

    #[test]
    fn kinds_of_the_common_parameters() {
        assert_eq!(P::Name.value_kind(), ValueKind::Text);
        assert_eq!(P::Mute.value_kind(), ValueKind::Bool);
        assert_eq!(P::SendEnabled(3).value_kind(), ValueKind::Bool);
        assert_eq!(P::Polarity.value_kind(), ValueKind::Int);
        assert_eq!(P::Fader.value_kind(), ValueKind::Float);
        assert_eq!(P::SendLevel(3).value_kind(), ValueKind::Float);
        assert_eq!(ValueKind::of(&ParameterValue::Float(1.0)), ValueKind::Float);
    }

    #[test]
    fn a_stored_value_of_another_kind_is_repaired() {
        use ParameterValue as V;
        assert_eq!(coerce_kind(&P::Fader, &V::Int(-10)), Some(V::Float(-10.0)));
        assert_eq!(coerce_kind(&P::Mute, &V::Int(1)), Some(V::Bool(true)));
        assert_eq!(coerce_kind(&P::Mute, &V::Float(0.0)), Some(V::Bool(false)));
        assert_eq!(coerce_kind(&P::Fader, &V::String("".into())), None);
        let name = V::String("1".into());
        assert_eq!(coerce_kind(&P::Name, &name), Some(name));
    }
}
