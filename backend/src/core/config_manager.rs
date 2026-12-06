//! Per-target artifact loading: struct dictionaries, app manifests,
//! telemetry layouts, command catalogs, connect-init sequences.
//!
//! Every artifact here is generator output -- each flight framework
//! has its own dictionary generator that emits this one neutral
//! format -- so this module knows layouts and schemas, never
//! frameworks. Provides field-level type information for decoding
//! telemetry and generating command forms.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

/* ----------------------------- Types ----------------------------- */

/// Constraint rails exported per field by the dictionary generator.
/// The vehicle enforces the same rails on load; ground-side checks are
/// the front door, the vehicle is the backstop. Each rail is held as
/// the dictionary wrote it, so an integer rail past 2^53 stays exact.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldConstraints {
    #[serde(default)]
    pub min: Option<serde_json::Number>,
    #[serde(default)]
    pub max: Option<serde_json::Number>,
    #[serde(default)]
    pub step: Option<serde_json::Number>,
    #[serde(default)]
    pub allowed: Option<Vec<serde_json::Number>>,
}

impl FieldConstraints {
    /// Check one numeric value against the rails, each rail read as an
    /// f64. Step granularity is measured from min (or zero) with a small
    /// epsilon for float representation.
    pub fn check(&self, v: f64) -> Result<(), String> {
        let rail = |r: &Option<serde_json::Number>| r.as_ref().and_then(serde_json::Number::as_f64);
        if let Some(min) = rail(&self.min) {
            if v < min {
                return Err(format!("{} below min {}", v, min));
            }
        }
        if let Some(max) = rail(&self.max) {
            if v > max {
                return Err(format!("{} above max {}", v, max));
            }
        }
        if let Some(step) = rail(&self.step) {
            let base = rail(&self.min).unwrap_or(0.0);
            if !on_float_step(v, step, base) {
                return Err(format!("{} not on step {} from {}", v, step, base));
            }
        }
        if let Some(allowed) = &self.allowed {
            let mut values = allowed.iter().filter_map(serde_json::Number::as_f64);
            if !values.any(|a| (a - v).abs() < 1e-9) {
                let set: Vec<f64> = allowed.iter().filter_map(|a| a.as_f64()).collect();
                return Err(format!("{} not in allowed set {:?}", v, set));
            }
        }
        Ok(())
    }

    /// Check one integer value against the rails exactly. An 8-byte
    /// integer field holds more than an f64 carries (2^53 + 1 reads as
    /// 2^53 there), so neither the value nor an integer rail passes
    /// through one, and a rail written with a fraction is compared as
    /// the real number it is. Step granularity is exact when the step
    /// and its base (min, or zero) are whole numbers; a fractional step
    /// takes the float rule of [`Self::check`].
    pub fn check_integer(&self, v: i128) -> Result<(), String> {
        use std::cmp::Ordering;
        if let Some(min) = &self.min {
            if compare_integer(v, min) == Some(Ordering::Less) {
                return Err(format!("{} below min {}", v, min));
            }
        }
        if let Some(max) = &self.max {
            if compare_integer(v, max) == Some(Ordering::Greater) {
                return Err(format!("{} above max {}", v, max));
            }
        }
        if let Some(step) = &self.step {
            let zero = serde_json::Number::from(0);
            let base = self.min.as_ref().unwrap_or(&zero);
            let on_step = match (whole_number(step), whole_number(base)) {
                (Some(s), Some(b)) if s > 0 => v.rem_euclid(s) == b.rem_euclid(s),
                (Some(_), Some(_)) => true,
                _ => on_float_step(
                    v as f64,
                    step.as_f64().unwrap_or(0.0),
                    base.as_f64().unwrap_or(0.0),
                ),
            };
            if !on_step {
                return Err(format!("{} not on step {} from {}", v, step, base));
            }
        }
        if let Some(allowed) = &self.allowed {
            if !allowed
                .iter()
                .any(|a| compare_integer(v, a) == Some(Ordering::Equal))
            {
                let set: Vec<String> = allowed.iter().map(|a| a.to_string()).collect();
                return Err(format!("{} not in allowed set [{}]", v, set.join(", ")));
            }
        }
        Ok(())
    }

    /// Check one float32 value against the rails in float32 terms: the
    /// value as it is written, against each rail as a float32 holds it
    /// (the float32 nearest the rail: nearest the integer itself where
    /// the dictionary's reader keeps the rail as a 64-bit integer, and
    /// nearest the reader's double otherwise, which covers a rail
    /// written with a fraction or an exponent and an integer too long
    /// for 64 bits). A
    /// number, the hex of the bytes it is written as and the number a
    /// read gives those bytes are one float32, so they get one verdict,
    /// and a value equal to a rail as written lies inside it: 0.1 under
    /// max 0.1, though the float32 holding 0.1 exceeds 0.1 as a double.
    /// A value is on its step when it is the float32 that some on-step
    /// value (min, or zero, plus a whole number of steps) is written as;
    /// [`on_single_step`] says how exactly that is decided. A step, or a
    /// min it counts from, at or past 2^128 is beyond every float32 and
    /// is not judged: each value is refused, the reason saying so.
    pub fn check_single(&self, v: f32) -> Result<(), String> {
        if let Some(min) = &self.min {
            if single_nearest(min).is_some_and(|rail| v < rail) {
                return Err(format!("{} below min {}", v, min));
            }
        }
        if let Some(max) = &self.max {
            if single_nearest(max).is_some_and(|rail| v > rail) {
                return Err(format!("{} above max {}", v, max));
            }
        }
        if let Some(step) = &self.step {
            let zero = serde_json::Number::from(0);
            let base = self.min.as_ref().unwrap_or(&zero);
            match on_single_step(v, step, base) {
                Some(true) => {}
                Some(false) => return Err(format!("{} not on step {} from {}", v, step, base)),
                None => {
                    return Err(format!(
                        "{} cannot be placed on step {} from {}: a rail at or past 2^128 is beyond any float32",
                        v, step, base
                    ))
                }
            }
        }
        if let Some(allowed) = &self.allowed {
            if !allowed.iter().any(|a| single_nearest(a) == Some(v)) {
                let set: Vec<String> = allowed.iter().map(|a| a.to_string()).collect();
                return Err(format!("{} not in allowed set [{}]", v, set.join(", ")));
            }
        }
        Ok(())
    }
}

/// The float32 nearest a rail as the dictionary writes it. An integer
/// rail is rounded once, from the integer: through a double first, one
/// past 2^53 can land on a tie it only lies beside and round the wrong
/// way.
fn single_nearest(rail: &serde_json::Number) -> Option<f32> {
    if let Some(r) = rail.as_i64() {
        return Some(r as f32);
    }
    if let Some(r) = rail.as_u64() {
        return Some(r as f32);
    }
    rail.as_f64().map(|r| r as f32)
}

/// The float32 step rule: `v` is the float32 that some on-step value,
/// `base` plus a whole number of steps, is written as. That is, an
/// on-step value lies among the reals that round to `v`.
///
/// The on-step values are placed without the rounding a plain
/// `base + k * step` picks up, which can cancel to the wrong answer
/// either way. Rails that are both whole numbers are held exactly, so
/// the test is integer arithmetic, anywhere in the float32 range. A
/// rail written with a fraction (0.1) is known only to half a unit in
/// the last place of the double holding it, so the on-step value is
/// computed with its rounding error carried along and allowed that much
/// slack, and no more: `-0.3 + 3 * 0.1` is zero to within what those
/// doubles can say, and nothing coarser is forgiven. A step that is not
/// positive checks nothing.
///
/// `None` when the step or its base is at or past 2^128, beyond every
/// float32: such a rail is not judged, and the caller refuses the value
/// saying so.
fn on_single_step(v: f32, step: &serde_json::Number, base: &serde_json::Number) -> Option<bool> {
    let (Some(step_f), Some(base_f)) = (step.as_f64(), base.as_f64()) else {
        return Some(true);
    };
    if step_f.is_nan() || step_f <= 0.0 {
        return Some(true);
    }
    if !v.is_finite() {
        return Some(false);
    }
    match (SingleRail::of(step), SingleRail::of(base)) {
        (SingleRail::Beyond, _) | (_, SingleRail::Beyond) => None,
        (SingleRail::Whole(_, step), SingleRail::Whole(below_zero, base)) => {
            Some(on_whole_step(v, step, base, below_zero))
        }
        _ => Some(on_fractional_step(
            v,
            HeldRail::of(step, step_f),
            HeldRail::of(base, base_f),
        )),
    }
}

/// A rail as the step test for a rail with a fraction holds it.
#[derive(Clone, Copy)]
struct HeldRail {
    /// The double nearest the rail.
    held: f64,
    /// What that double leaves out of an integer rail it cannot hold
    /// (one past 2^53): a whole number, known exactly, and carried into
    /// the sum so the rail counts as the integer it is. Zero otherwise.
    left_out: f64,
    /// How far a rail written with a fraction may lie from its double:
    /// half a unit in the double's last place, since it was written in
    /// decimal. Not known, so allowed as slack. Zero for a whole rail.
    undecided: f64,
}

impl HeldRail {
    fn of(rail: &serde_json::Number, held: f64) -> Self {
        let integer = (rail.as_i64().map(i128::from)).or(rail.as_u64().map(i128::from));
        let left_out = integer.map_or(0.0, |r| (r - held as i128) as f64);
        let undecided = if held.fract() == 0.0 {
            0.0
        } else {
            (held.abs().next_up() - held.abs()) / 2.0
        };
        Self {
            held,
            left_out,
            undecided,
        }
    }
}

/// A rail as the float32 step rule holds it.
enum SingleRail {
    /// A whole number under 2^128: whether it is below zero, and its
    /// size. Every whole number a float32 rounds from is one of these.
    Whole(bool, u128),
    /// A number with a fraction, held as its double.
    Fractional,
    /// At or past 2^128 either way.
    Beyond,
}

impl SingleRail {
    fn of(rail: &serde_json::Number) -> Self {
        if let Some(r) = rail.as_i64() {
            return Self::Whole(r < 0, r.unsigned_abs().into());
        }
        if let Some(r) = rail.as_u64() {
            return Self::Whole(false, r.into());
        }
        match rail.as_f64() {
            Some(r) if r.abs() >= 2f64.powi(128) => Self::Beyond,
            Some(r) if r.fract() == 0.0 => Self::Whole(r < 0.0, r.abs() as u128),
            _ => Self::Fractional,
        }
    }
}

/// The reals that round to `v`, as (how far below `v`, how far above):
/// half the gap to each neighbouring float32. Exact as doubles.
fn single_reach(v: f32) -> (f64, f64) {
    let at = f64::from(v);
    let below = (at - f64::from(v.next_down())) / 2.0;
    let above = (f64::from(v.next_up()) - at) / 2.0;
    // The largest float32 has no finite neighbour above (and the most
    // negative none below); it reaches as far as it does the other way.
    match (below.is_finite(), above.is_finite()) {
        (true, false) => (below, below),
        (false, true) => (above, above),
        _ => (below, above),
    }
}

/// [`on_single_step`] for whole-number rails, in integers: whether a
/// whole number congruent to the base modulo `step` rounds to `v`. The
/// base comes as its size and whether it is below zero, `step` is
/// positive, and both are under 2^128.
///
/// Everything is held unsigned, where the whole float32 range fits (its
/// largest value reaches short of 2^128) and no sum here can overflow.
/// A `v` below zero is judged as its mirror image: `-v` against the
/// base negated, which is the same question.
fn on_whole_step(v: f32, step: u128, base: u128, base_below_zero: bool) -> bool {
    let (v, base_below_zero) = if v.is_sign_negative() {
        (-v, !base_below_zero)
    } else {
        (v, base_below_zero)
    };
    let at = f64::from(v);
    let (below, above) = single_reach(v);
    let (low, high) = (at - below, at + above);
    // A real exactly halfway between two float32s rounds to the one
    // whose last bit is even.
    let takes_ties = v.to_bits() & 1 == 0;
    // The whole numbers that round to `v`: `first` to `last`. Zero's
    // reach starts a hair below zero, which the cast takes as zero.
    let mut first = low.ceil() as u128;
    if low.fract() == 0.0 && !takes_ties {
        first += 1;
    }
    let mut last = high.floor() as u128;
    if high.fract() == 0.0 && !takes_ties {
        last -= 1;
    }
    if first > last {
        return false;
    }
    let rem = |n: u128| match (u64::try_from(n), u64::try_from(step)) {
        (Ok(n), Ok(step)) => u128::from(n % step),
        _ => n % step,
    };
    // Where the on-step values and `first` fall within one step, each
    // counted up from a multiple of the step.
    let base_at = match rem(base) {
        0 => 0,
        r if base_below_zero => step - r,
        r => r,
    };
    let first_at = rem(first);
    // How far past `first` the next on-step value lies.
    let ahead = if base_at >= first_at {
        base_at - first_at
    } else {
        step - (first_at - base_at)
    };
    ahead <= last - first
}

/// [`on_single_step`] when a rail has a fraction. Each candidate
/// `base + k * step` is compared with each end of the float32's reach
/// without being rounded first: the candidate's distance from the end
/// is a sum of doubles (the base, the step's product with its rounding
/// error from a fused multiply, the value, the reach, the slack), and
/// [`sum_sign`] gives that sum's sign exactly. So a part far below the
/// last place of the rest still decides: 2^-20 beside 2^38 puts the
/// candidate past a tie, not on it. An integer rail too long for its
/// double comes with what the double left out ([`HeldRail`]), which
/// joins the sum: the rail counts as the integer it is. The slack is
/// only what is not known, how far a rail written with a fraction lies
/// from its double: the base's, and the step's taken `k` times.
///
/// The reals that round to `v` end at the points halfway to its
/// neighbours, and such a tie goes to the float32 whose last bit is
/// even. So the ends count for an even `v` and not for an odd one, here
/// as in [`on_whole_step`], with the slack added outside them: an
/// on-step value known exactly to sit on an odd `v`'s tie is written as
/// the neighbour, and `v` is off its step; one the rails leave
/// undecided there may lie inside, and `v` is on it.
///
/// Past 2^53 steps every value is on its step, for one of two reasons.
/// A step with a fraction has half a step of slack or more by then, so
/// every value is as near an on-step value as the rails can tell. A
/// whole step leaves only a base with a fraction, which lies under
/// 2^52, so `v` is 2^52 steps from zero or more and reaches across
/// more than one step whatever the base. Two whole rails never come
/// here.
fn on_fractional_step(v: f32, step: HeldRail, base: HeldRail) -> bool {
    use std::cmp::Ordering;
    let at = f64::from(v);
    let nearest = ((at - base.held) / step.held).round();
    if !nearest.is_finite() || nearest.abs() >= 2f64.powi(53) {
        return true;
    }
    let (below, above) = single_reach(v);
    let takes_ties = v.to_bits() & 1 == 0;
    // The quotient above is rounded; its whole number of steps is right
    // to within one while it is small against 2^53, a few beyond that.
    let span: i32 = if nearest.abs() < 2f64.powi(49) { 1 } else { 4 };
    let offsets = std::iter::once(0).chain((1..=span).flat_map(|d| [-d, d]));
    offsets.into_iter().any(|offset: i32| {
        let k = nearest + f64::from(offset);
        // `k * step`, exactly, as each product and what its rounding
        // dropped: of the step's double, and of what that double left
        // out of an integer step.
        let product = k * step.held;
        let product_low = k.mul_add(step.held, -product);
        let extra = k * step.left_out;
        let extra_low = k.mul_add(step.left_out, -extra);
        let slack = base.undecided + k.abs() * step.undecided;
        // The candidate less `v`, then less each end of the reach.
        let from_v = [
            base.held,
            base.left_out,
            product,
            product_low,
            extra,
            extra_low,
            -at,
        ];
        let past = |end: f64, slack: f64| {
            let mut terms = [0.0; 9];
            terms[..7].copy_from_slice(&from_v);
            (terms[7], terms[8]) = (end, slack);
            sum_sign(terms)
        };
        if takes_ties {
            past(below, slack) != Ordering::Less && past(-above, -slack) != Ordering::Greater
        } else {
            past(below, slack) == Ordering::Greater && past(-above, -slack) == Ordering::Less
        }
    })
}

/// The sign of a sum of doubles, exactly. Each term is added into a
/// list of parts that do not overlap, smallest first: an addition's
/// rounding error is kept as a part of its own (the two-sum identity),
/// so the parts always sum to the terms taken so far, and the largest
/// part that is not zero has the sign of the whole. No term or partial
/// sum may overflow; the float32 step test stays far below that.
fn sum_sign<const N: usize>(terms: [f64; N]) -> std::cmp::Ordering {
    let two_sum = |a: f64, b: f64| {
        let sum = a + b;
        let b_part = sum - a;
        (sum, (a - (sum - b_part)) + (b - b_part))
    };
    let mut parts = [0.0; N];
    // A zero term adds nothing and is passed over; most sums here have
    // several (an integer rail's left-out part is rarely there).
    let counted = terms.into_iter().filter(|term| *term != 0.0);
    for (held, term) in counted.enumerate() {
        let mut carry = term;
        for part in &mut parts[..held] {
            (carry, *part) = two_sum(carry, *part);
        }
        parts[held] = carry;
    }
    let largest = parts.iter().rev().find(|part| **part != 0.0);
    largest.map_or(std::cmp::Ordering::Equal, |part| part.total_cmp(&0.0))
}

/// The float step rule: `v` lies a whole number of steps from `base`,
/// within a small epsilon for float representation. A step that is not
/// positive checks nothing.
fn on_float_step(v: f64, step: f64, base: f64) -> bool {
    if step <= 0.0 {
        return true;
    }
    let n = (v - base) / step;
    (n - n.round()).abs() <= 1e-6
}

/// A rail as a whole number, when it is one: an integer rail, or a
/// float rail without a fraction inside i128.
fn whole_number(rail: &serde_json::Number) -> Option<i128> {
    if let Some(r) = rail.as_i64() {
        return Some(r.into());
    }
    if let Some(r) = rail.as_u64() {
        return Some(r.into());
    }
    let r = rail.as_f64()?;
    (r.fract() == 0.0 && r.abs() < 2f64.powi(127)).then_some(r as i128)
}

/// How an integer compares with a rail, exactly. An integer rail is
/// compared as an integer. A float rail is compared as the real number
/// it is, through its floor: an integer equal to the floor of a rail
/// with a fraction lies below the rail.
fn compare_integer(v: i128, rail: &serde_json::Number) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering;
    if let Some(r) = rail.as_i64() {
        return Some(v.cmp(&r.into()));
    }
    if let Some(r) = rail.as_u64() {
        return Some(v.cmp(&r.into()));
    }
    let r = rail.as_f64()?;
    let bound = 2f64.powi(127);
    if r.is_nan() {
        return None;
    }
    if r >= bound {
        return Some(Ordering::Less);
    }
    if r < -bound {
        return Some(Ordering::Greater);
    }
    let floor = r.floor();
    Some(match v.cmp(&(floor as i128)) {
        Ordering::Equal if floor < r => Ordering::Less,
        order => order,
    })
}

/// A single field in a struct.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldDef {
    pub name: String,
    #[serde(rename = "type")]
    pub field_type: String,
    pub offset: usize,
    pub size: usize,
    #[serde(default)]
    pub value: serde_json::Value,
    #[serde(default)]
    pub element_type: Option<String>,
    #[serde(default)]
    pub dims: Option<Vec<usize>>,
    /// Rails from the dictionary; array fields apply them per element.
    #[serde(default)]
    pub constraints: Option<FieldConstraints>,
    /// For `type = "nested"` fields: the STRUCT-category fragment this
    /// field's bytes instantiate (one or more times, two levels max).
    #[serde(default, rename = "struct")]
    pub struct_ref: Option<String>,
    /// For integer fields whose values are named: the entry in the
    /// dictionary's `enums` table that names them. Display only; the
    /// wire value is what the field's type says.
    #[serde(default, rename = "enum", skip_serializing_if = "Option::is_none")]
    pub enum_ref: Option<String>,
}

/// The category of a registered data block, as dictionaries name it
/// (`StructDef::category`) and as a block read asks for it by index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DataCategory {
    StaticParam,
    TunableParam,
    State,
    Input,
    Output,
}

impl DataCategory {
    /// The category a block read names by index: 0 STATIC_PARAM,
    /// 1 TUNABLE_PARAM, 2 STATE, 3 INPUT, 4 OUTPUT.
    pub fn from_index(index: u8) -> Option<Self> {
        match index {
            0 => Some(Self::StaticParam),
            1 => Some(Self::TunableParam),
            2 => Some(Self::State),
            3 => Some(Self::Input),
            4 => Some(Self::Output),
            _ => None,
        }
    }

    /// The category a dictionary struct declares; None for struct
    /// kinds that are not registered blocks (commands, telemetry
    /// replies, nested type definitions).
    pub fn from_dict_name(name: &str) -> Option<Self> {
        match name {
            "STATIC_PARAM" => Some(Self::StaticParam),
            "TUNABLE_PARAM" => Some(Self::TunableParam),
            "STATE" => Some(Self::State),
            "INPUT" => Some(Self::Input),
            "OUTPUT" => Some(Self::Output),
            _ => None,
        }
    }

    /// The name dictionaries give the category (the inverse of
    /// [`Self::from_dict_name`]), for diagnostics.
    pub fn dict_name(self) -> &'static str {
        match self {
            Self::StaticParam => "STATIC_PARAM",
            Self::TunableParam => "TUNABLE_PARAM",
            Self::State => "STATE",
            Self::Input => "INPUT",
            Self::Output => "OUTPUT",
        }
    }
}

/// A struct definition with its fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StructDef {
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub size: usize,
    #[serde(default)]
    pub opcode: Option<String>,
    #[serde(default)]
    pub fields: Vec<FieldDef>,
    /// Producer-stated layout hash ("0x" hex), exported by the
    /// producing generator for spec-defined structs. When present it
    /// is THE hash the vehicle verifies -- consumers must not
    /// recompute.
    #[serde(default)]
    pub layout_hash: Option<String>,
    /// The canonical field-spec string the hash derives from
    /// (diagnostic surface; the hash is the contract).
    #[serde(default)]
    pub canonical_spec: Option<String>,
    /// Packed layout marker (no alignment padding between fields).
    #[serde(default)]
    pub packed: Option<bool>,
}

impl StructDef {
    /// The producer-stated layout hash as the u32 the prelude carries,
    /// when the dictionary exports one.
    pub fn layout_hash_u32(&self) -> Option<u32> {
        let s = self.layout_hash.as_deref()?;
        let hex = s.trim_start_matches("0x").trim_start_matches("0X");
        u32::from_str_radix(hex, 16).ok()
    }
}

/// A component's struct dictionary (one JSON file).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentDict {
    pub component: String,
    /// Byte order of payload field values AS THEY ARRIVE at this
    /// system's boundary: "le" (default) or "be". Stamped by the
    /// producing generator from evidence -- an ELF's own ident
    /// byte, a serialization spec -- never hand-set. Describes the
    /// wire, not the target CPU: a boundary proxy that normalizes
    /// order changes what gets stamped.
    #[serde(default)]
    pub byte_order: Option<String>,
    #[serde(default)]
    pub structs: HashMap<String, StructDef>,
    #[serde(default)]
    pub enums: HashMap<String, serde_json::Value>,
    /// Optional command-surface capabilities the producer declares
    /// for this component (e.g. "readback" on the executive). Absent
    /// on older dictionaries; treated as empty.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

impl ComponentDict {
    /// True when this dictionary's payload values are big-endian.
    pub fn big_endian(&self) -> bool {
        matches!(self.byte_order.as_deref(), Some("be"))
    }
}

/// Inline a struct's nested fields: a `type = "nested"` field with a
/// fragment reference expands to the fragment's leaves at absolute
/// offsets, one entry per instance when the field spans multiple
/// (names become `field[i].leaf`). Two levels max per the dictionary
/// contract. Display and encode paths use the result directly -- the
/// offsets are payload-absolute.
pub fn expanded_fields(dict: &ComponentDict, fields: &[FieldDef], depth: u8) -> Vec<FieldDef> {
    let mut out = Vec::new();
    for f in fields {
        let fragment = (f.field_type == "nested" && depth < 2)
            .then_some(f.struct_ref.as_ref())
            .flatten()
            .and_then(|r| dict.structs.get(r));
        match fragment {
            Some(frag) if frag.size > 0 => {
                let count = (f.size / frag.size).max(1);
                let inner = expanded_fields(dict, &frag.fields, depth + 1);
                for i in 0..count {
                    for leaf in &inner {
                        let mut l = leaf.clone();
                        l.offset = f.offset + i * frag.size + leaf.offset;
                        l.name = if count > 1 {
                            format!("{}[{}].{}", f.name, i, leaf.name)
                        } else {
                            format!("{}.{}", f.name, leaf.name)
                        };
                        out.push(l);
                    }
                }
            }
            _ => out.push(f.clone()),
        }
    }
    out
}

/// A leaf's own name: the last segment of the path `expanded_fields`
/// gives a nested leaf (`field[i].leaf`, `field.leaf`); a top-level
/// field is its own leaf.
pub fn leaf_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

/// All loaded struct dictionaries keyed by component name.
#[derive(Debug, Clone, Default)]
pub struct StructDictionary {
    pub components: HashMap<String, ComponentDict>,
}

/* ----------------------------- Loading ----------------------------- */

impl StructDictionary {
    /// True when any component in this dictionary set declares the
    /// named command-surface capability. Capabilities are per-target
    /// facts (the executive declares them for the vehicle), so the
    /// union across components is the right read.
    pub fn has_capability(&self, name: &str) -> bool {
        self.components
            .values()
            .any(|c| c.capabilities.iter().any(|cap| cap == name))
    }

    /// All capabilities declared across this dictionary set, sorted
    /// and deduplicated -- the target's capability list for the API.
    pub fn capabilities(&self) -> Vec<String> {
        let mut caps: Vec<String> = self
            .components
            .values()
            .flat_map(|c| c.capabilities.iter().cloned())
            .collect();
        caps.sort();
        caps.dedup();
        caps
    }

    /// Load all JSON struct dictionaries from a directory.
    pub fn load_dir(dir: &Path) -> Result<Self, String> {
        let mut components = HashMap::new();

        if !dir.exists() {
            return Err(format!("Directory does not exist: {}", dir.display()));
        }

        for entry in std::fs::read_dir(dir).map_err(|e| format!("{}: {}", dir.display(), e))? {
            let entry = entry.map_err(|e| format!("read_dir: {}", e))?;
            let path = entry.path();

            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            // Skip non-struct-dict files (e.g. app_manifest.json)
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.starts_with("app_") || name.starts_with("manifest") {
                    continue;
                }
            }

            let content =
                std::fs::read_to_string(&path).map_err(|e| format!("{}: {}", path.display(), e))?;

            match serde_json::from_str::<ComponentDict>(&content) {
                Ok(dict) => {
                    check_byte_order(dict.byte_order.as_deref())
                        .map_err(|e| format!("{}: {}", path.display(), e))?;
                    tracing::info!(
                        "Loaded struct dict: {} ({} structs)",
                        dict.component,
                        dict.structs.len()
                    );
                    components.insert(dict.component.clone(), dict);
                }
                Err(e) => {
                    tracing::warn!("Failed to parse {}: {}", path.display(), e);
                }
            }
        }

        tracing::info!(
            "Loaded {} component dictionaries from {}",
            components.len(),
            dir.display()
        );
        Ok(Self { components })
    }

    /// Decode a binary payload using a struct definition, each value in
    /// the dictionary's byte order.
    ///
    /// Returns a JSON object with field names mapped to decoded values.
    pub fn decode_payload(
        &self,
        component: &str,
        struct_name: &str,
        data: &[u8],
    ) -> Option<serde_json::Value> {
        let dict = self.components.get(component)?;
        let sdef = dict.structs.get(struct_name)?;

        // Nested fields expand to their fragment leaves at absolute
        // offsets, so the newly spec-defined nested structs decode
        // (and display) leaf by leaf instead of as opaque blobs.
        let mut fields = serde_json::Map::new();
        for field in &expanded_fields(dict, &sdef.fields, 0) {
            if field.offset + field.size > data.len() {
                continue;
            }
            let value = decode_field(data, field, dict.big_endian());
            fields.insert(field.name.clone(), value);
        }

        Some(serde_json::Value::Object(fields))
    }

    /// Get all struct definitions for a component.
    pub fn get_component(&self, name: &str) -> Option<&ComponentDict> {
        self.components.get(name)
    }

    /// Validate struct dictionary contents. Returns list of warnings.
    pub fn validate(&self) -> Vec<String> {
        let mut warnings = Vec::new();

        for (comp_name, dict) in &self.components {
            if dict.structs.is_empty() {
                warnings.push(format!("{}: no structs defined", comp_name));
            }
            for (sname, sdef) in &dict.structs {
                if sdef.fields.is_empty() && sdef.size > 0 {
                    warnings.push(format!(
                        "{}/{}: has size {} but no fields",
                        comp_name, sname, sdef.size
                    ));
                }
                // Check field offsets don't exceed struct size
                for field in &sdef.fields {
                    if sdef.size > 0 && field.offset + field.size > sdef.size && field.size > 0 {
                        warnings.push(format!(
                            "{}/{}.{}: field extends past struct (offset {} + size {} > {})",
                            comp_name, sname, field.name, field.offset, field.size, sdef.size
                        ));
                    }
                }
            }
        }

        warnings
    }

    /// Decode variable-length payload, optionally restricted to a specific component.
    pub fn decode_variable_length_for(
        &self,
        category: &str,
        data: &[u8],
        component_hint: Option<&str>,
    ) -> Option<(String, String, String, serde_json::Value)> {
        let data_len = data.len();

        for dict in self.components.values() {
            // If component hint provided, only search matching components
            if let Some(hint) = component_hint {
                let dn = dict.component.to_lowercase();
                let hn = hint.to_lowercase();
                if dn != hn && !dn.contains(&hn) && !hn.contains(&dn) {
                    continue;
                }
            }
            let mut candidates: Vec<(&str, &StructDef)> = Vec::new();
            for (sname, sdef) in &dict.structs {
                if sdef.category == category && !sdef.fields.is_empty() && sdef.size > 0 {
                    candidates.push((sname, sdef));
                }
            }

            // Try each pair (header, entry) where header is the SMALLER struct
            // and header.size + N*entry.size == data_len
            for i in 0..candidates.len() {
                for j in 0..candidates.len() {
                    if i == j {
                        continue;
                    }
                    let (hdr_name, hdr_def) = candidates[i];
                    let (ent_name, ent_def) = candidates[j];

                    // Header must be smaller than data
                    if hdr_def.size >= data_len {
                        continue;
                    }

                    let remainder = data_len - hdr_def.size;
                    if ent_def.size == 0
                        || remainder == 0
                        || !remainder.is_multiple_of(ent_def.size)
                    {
                        continue;
                    }

                    let n_entries = remainder / ent_def.size;

                    // Decode header and validate: at least one header field
                    // should match the entry count (e.g. numTasks == n_entries).
                    // This prevents matching the wrong pair orientation.
                    let mut hdr_fields = serde_json::Map::new();
                    let mut count_matches = false;
                    for field in &hdr_def.fields {
                        if field.offset + field.size <= hdr_def.size {
                            // An integer field of any width holding the
                            // entry count, read from its bytes (an 8-byte
                            // one reads as text).
                            if scalar(data, field, dict.big_endian())
                                == Some(Scalar::Integer(n_entries as i128))
                            {
                                count_matches = true;
                            }
                            hdr_fields.insert(
                                field.name.clone(),
                                decode_field(data, field, dict.big_endian()),
                            );
                        }
                    }

                    // If no header field matches the entry count, this is likely
                    // the wrong pair orientation. Skip unless no other match found.
                    if !count_matches && candidates.len() > 1 {
                        continue;
                    }

                    let mut result = serde_json::Map::new();
                    result.insert("header".into(), serde_json::Value::Object(hdr_fields));

                    // Decode entries
                    let mut entries = Vec::with_capacity(n_entries);
                    for idx in 0..n_entries {
                        let base = hdr_def.size + idx * ent_def.size;
                        let entry_data = &data[base..base + ent_def.size];
                        let mut ent_fields = serde_json::Map::new();
                        for field in &ent_def.fields {
                            if field.offset + field.size <= ent_def.size {
                                ent_fields.insert(
                                    field.name.clone(),
                                    decode_field(entry_data, field, dict.big_endian()),
                                );
                            }
                        }
                        entries.push(serde_json::Value::Object(ent_fields));
                    }
                    result.insert("entries".into(), serde_json::Value::Array(entries));

                    return Some((
                        dict.component.clone(),
                        hdr_name.to_string(),
                        ent_name.to_string(),
                        serde_json::Value::Object(result),
                    ));
                }
            }
        }

        None
    }
}

/* ----------------------------- Field Decoding ----------------------------- */

/// A scalar field's value as its bytes hold it: an integer exactly, a
/// float as the f64 it widens to, which is the number a parameter read
/// gives it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Scalar {
    Integer(i128),
    Float(f64),
}

/// The scalar `field` holds in `data`, read by its (type, size) in the
/// dictionary's byte order; None for a (type, size) that holds none (an
/// array, a string, a nested blob, an odd width). A bool is its byte.
/// The parameter read decodes every scalar through this, and the update's
/// rails judge a field sent as the hex of its bytes through it too.
pub fn scalar(data: &[u8], field: &FieldDef, big_endian: bool) -> Option<Scalar> {
    let off = field.offset;
    // The field's N bytes, least significant first.
    let le = |n: usize| {
        let mut bytes = [0u8; 8];
        bytes[..n].copy_from_slice(&data[off..off + n]);
        if big_endian {
            bytes[..n].reverse();
        }
        bytes
    };
    let unsigned = |n: usize| u64::from_le_bytes(le(n));
    // Sign-extended from the field's top bit.
    let signed = |n: usize| ((unsigned(n) << (64 - 8 * n)) as i64) >> (64 - 8 * n);
    Some(match (field.field_type.as_str(), field.size) {
        ("uint" | "bool", 1) | ("uint", 2 | 4 | 8) => Scalar::Integer(unsigned(field.size).into()),
        ("int", n @ (1 | 2 | 4 | 8)) => Scalar::Integer(signed(n).into()),
        ("float", 4) => Scalar::Float(f32::from_bits(unsigned(4) as u32).into()),
        ("float" | "double", 8) => Scalar::Float(f64::from_bits(unsigned(8))),
        _ => return None,
    })
}

/// One field's value from a parameter block, read by its (type, size)
/// in the dictionary's byte order. An 8-byte integer reads as a string
/// holding its exact decimal value: a JSON number past 2^53 does not
/// survive a browser's JSON.parse, so a number there would come back
/// changed. A narrower integer, and a bool (its byte, so a value other
/// than 0 or 1 shows as it is), reads as a number. A float reads as a
/// number unless JSON cannot carry it through a browser: one that is
/// not finite (JSON has no NaN or infinity) or is negative zero (a
/// browser writes -0 as 0). That float, and a type no scalar arm reads
/// (an array, a string, a nested blob), comes back as the hex of its
/// bytes, the form an update takes back unchanged.
fn decode_field(data: &[u8], field: &FieldDef, big_endian: bool) -> serde_json::Value {
    let off = field.offset;
    match scalar(data, field, big_endian) {
        Some(Scalar::Integer(v)) if field.size == 8 => serde_json::Value::String(v.to_string()),
        // Every narrower integer fits an i64.
        Some(Scalar::Integer(v)) => serde_json::Value::from(v as i64),
        Some(Scalar::Float(v)) if v.is_finite() && !(v == 0.0 && v.is_sign_negative()) => {
            serde_json::json!(v)
        }
        _ => {
            let bytes = &data[off..off + field.size.min(data.len() - off)];
            serde_json::json!(hex::encode(bytes))
        }
    }
}

/* ----------------------------- App Manifest ----------------------------- */

/// A component entry from the application manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestComponent {
    pub name: String,
    #[serde(rename = "fullUid")]
    pub full_uid: String,
    #[serde(default, rename = "type")]
    pub comp_type: String,
    #[serde(default, rename = "instanceIndex")]
    pub instance_index: Option<u32>,
    #[serde(default, rename = "dataFile")]
    pub data_file: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

/// Application manifest loaded from JSON build artifact.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppManifest {
    pub application: String,
    #[serde(default)]
    pub description: String,
    pub components: Vec<ManifestComponent>,
    #[serde(flatten)]
    pub extra: HashMap<String, Json>,
}

impl AppManifest {
    /// Load manifest from a JSON file path.
    pub fn load(path: &Path) -> Result<Self, String> {
        let content =
            std::fs::read_to_string(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        serde_json::from_str(&content).map_err(|e| format!("{}: {}", path.display(), e))
    }

    /// Validate manifest contents. Returns list of warnings (non-fatal).
    pub fn validate(&self) -> Vec<String> {
        let mut warnings = Vec::new();

        if self.application.is_empty() {
            warnings.push("Missing 'application' name".to_string());
        }
        if self.components.is_empty() {
            warnings.push("No components defined".to_string());
        }

        // Check for Executive (UID 0x000000) -- the one guaranteed component
        let has_executive = self.components.iter().any(|c| {
            let uid = c.full_uid.trim_start_matches("0x").trim_start_matches("0X");
            uid == "000000"
        });
        if !has_executive {
            warnings.push("No Executive component (fullUid 0x000000) found".to_string());
        }

        // Check for duplicate UIDs
        let mut seen = std::collections::HashSet::new();
        for c in &self.components {
            if !seen.insert(&c.full_uid) {
                warnings.push(format!("Duplicate fullUid: {}", c.full_uid));
            }
        }

        // Validate UID format
        for c in &self.components {
            let uid_clean = c.full_uid.trim_start_matches("0x").trim_start_matches("0X");
            if u32::from_str_radix(uid_clean, 16).is_err() {
                warnings.push(format!(
                    "Invalid fullUid '{}' for component '{}'",
                    c.full_uid, c.name
                ));
            }
        }

        warnings
    }

    /// Get component list as (fullUid_u32, display_name) pairs for telemetry routing.
    /// (fullUid, display name, dictionary key) per component. The
    /// dictionary key is the manifest's dataFile stem -- the
    /// generator-emitted exact join to the struct-dict component.
    /// None only on manifests predating the field; consumers fall
    /// back to name matching there and say so.
    pub fn component_dict_joins(&self) -> Vec<(u32, String, Option<String>)> {
        self.components
            .iter()
            .filter_map(|c| {
                let uid_clean = c.full_uid.trim_start_matches("0x").trim_start_matches("0X");
                let uid = u32::from_str_radix(uid_clean, 16).ok()?;
                let display = if let Some(idx) = c.instance_index {
                    format!("{}#{}", c.name, idx)
                } else {
                    c.name.clone()
                };
                let key = c
                    .data_file
                    .as_ref()
                    .map(|f| f.trim_end_matches(".json").to_string());
                Some((uid, display, key))
            })
            .collect()
    }

    /// The dictionary key for one component by fullUid (dataFile stem).
    pub fn dict_key_for(&self, full_uid: u32) -> Option<String> {
        self.components.iter().find_map(|c| {
            let uid_clean = c.full_uid.trim_start_matches("0x").trim_start_matches("0X");
            if u32::from_str_radix(uid_clean, 16).ok()? != full_uid {
                return None;
            }
            c.data_file
                .as_ref()
                .map(|f| f.trim_end_matches(".json").to_string())
        })
    }
}

/* ----------------------------- Telemetry Config ----------------------------- */

/// A single plot definition within a telemetry layout.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlotDef {
    pub title: String,
    pub channels: Vec<String>,
    #[serde(default = "default_plot_height")]
    pub height: u16,
}

fn default_plot_height() -> u16 {
    180
}

/// A named collection of plots (a "layout" or "screen").
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryLayout {
    pub name: String,
    pub plots: Vec<PlotDef>,
}

/// Telemetry display configuration loaded from a target's telemetry.json.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryConfig {
    #[serde(default)]
    pub layouts: Vec<TelemetryLayout>,
}

/* ----------------------------- Command Config ----------------------------- */

/// A field in a command definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandFieldDef {
    pub name: String,
    #[serde(rename = "type")]
    pub field_type: String,
    #[serde(default)]
    pub desc: String,
    #[serde(default)]
    pub default: Option<serde_json::Value>,
}

/// A single command definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandDef {
    pub name: String,
    pub opcode: String,
    #[serde(default)]
    pub desc: String,
    #[serde(default)]
    pub fields: Vec<CommandFieldDef>,
}

/// Commands for a component.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentCommands {
    #[serde(rename = "fullUid")]
    pub full_uid: String,
    pub commands: Vec<CommandDef>,
}

/// Quick command button.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuickCommand {
    pub label: String,
    #[serde(rename = "fullUid")]
    pub full_uid: String,
    pub opcode: String,
    #[serde(default)]
    pub desc: String,
    /// Hex payload the button sends. Generators spell the key
    /// `payloadHex`; both spellings load, and it serves as `payload`.
    #[serde(default, alias = "payloadHex")]
    pub payload: Option<String>,
}

/// Command configuration loaded from commands.json.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandConfig {
    #[serde(default, rename = "quickCommands")]
    pub quick_commands: Vec<QuickCommand>,
    #[serde(default)]
    pub components: HashMap<String, ComponentCommands>,
}

impl CommandConfig {
    /// Parse a `commands.json` file from disk into a `CommandConfig`.
    /// Returns a human-readable error string on parse or I/O failure.
    pub fn load(path: &Path) -> Result<Self, String> {
        let content =
            std::fs::read_to_string(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        serde_json::from_str(&content).map_err(|e| format!("{}: {}", path.display(), e))
    }
}

impl TelemetryConfig {
    /// Load from a JSON file.
    pub fn load(path: &Path) -> Result<Self, String> {
        let content =
            std::fs::read_to_string(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        serde_json::from_str(&content).map_err(|e| format!("{}: {}", path.display(), e))
    }

    /// Validate layout definitions. Returns list of warnings.
    pub fn validate(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        for layout in &self.layouts {
            if layout.name.is_empty() {
                warnings.push("Layout has empty name".to_string());
            }
            if layout.plots.is_empty() {
                warnings.push(format!("Layout '{}' has no plots", layout.name));
            }
            for plot in &layout.plots {
                if plot.channels.is_empty() {
                    warnings.push(format!(
                        "Plot '{}' in layout '{}' has no channels",
                        plot.title, layout.name
                    ));
                }
            }
        }
        warnings
    }
}

/* ----------------------------- Record Table ----------------------------- */

/// A generated record dictionary (`records.json` in the target
/// config directory) for wires whose packets carry concatenated
/// variable-length records addressed by an id field. This IS the
/// dictionary for record-shaped telemetry -- some frameworks
/// downlink per-channel records rather than fixed structs, and
/// forcing that shape through struct dictionaries shreds one clean
/// generated file into dozens of single-field fakes. One table
/// carries the record header shape, every channel's id, name,
/// type, and value size, and the wire byte order; the engine reads
/// it without learning the framework.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordTable {
    /// Packet address (APID) whose payloads are record streams.
    pub record_apid: String,
    /// Byte offset of the id field within a record.
    pub id_offset: usize,
    /// Width of the id field (2 or 4, big-endian per the wire).
    pub id_size: usize,
    /// Total fixed header bytes before each record's value.
    pub header_size: usize,
    /// Bytes at the start of every record-stream packet before its
    /// first record (a packet-level descriptor, for wires that carry
    /// one); zero when records start at the payload's first byte.
    #[serde(default)]
    pub packet_prefix: usize,
    /// Byte order of record values ("le" default) -- same semantics
    /// as a struct dictionary's stamp.
    #[serde(default)]
    pub byte_order: Option<String>,
    /// Packet addresses that are known-but-not-decoded (skipped
    /// silently, not counted unroutable -- deliberate non-decode is
    /// not noise).
    #[serde(default)]
    pub skip_apids: Vec<String>,
    pub records: Vec<RecordDef>,
    /// Records on the record stream that are known but not decoded
    /// (strings, aggregates): their wire layout lets the walker step
    /// over them so the records after them in a packet still decode.
    #[serde(default)]
    pub skip: Vec<SkipDef>,
}

/// One undecoded record: its id and how many bytes it occupies.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkipDef {
    pub id: u32,
    pub channel: String,
    pub layout: Vec<LayoutStep>,
}

/// One segment of an undecoded value's wire layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LayoutStep {
    /// This many bytes.
    Fixed { fixed: usize },
    /// A big-endian length of this width, then that many bytes.
    Prefixed { prefixed: usize },
}

/// Bytes an undecoded value occupies at the start of `data`, or None
/// when the data ends before the layout does.
pub fn skip_len(layout: &[LayoutStep], data: &[u8]) -> Option<usize> {
    let mut pos = 0usize;
    for step in layout {
        match *step {
            LayoutStep::Fixed { fixed } => pos += fixed,
            LayoutStep::Prefixed { prefixed } => {
                let bytes = data.get(pos..pos + prefixed)?;
                let len = bytes.iter().fold(0usize, |acc, &b| (acc << 8) | b as usize);
                pos += prefixed + len;
            }
        }
        if pos > data.len() {
            return None;
        }
    }
    Some(pos)
}

/// One channel: its record id on the wire, its display name, and
/// its value type/size.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordDef {
    pub id: u32,
    pub channel: String,
    #[serde(rename = "type")]
    pub field_type: String,
    pub size: usize,
    /// Producer commentary carried for humans; never interpreted.
    #[serde(default)]
    pub annotation: Option<String>,
}

impl RecordTable {
    pub fn load(path: &Path) -> Result<Self, String> {
        let content =
            std::fs::read_to_string(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        let table: RecordTable =
            serde_json::from_str(&content).map_err(|e| format!("{}: {}", path.display(), e))?;
        table
            .validate()
            .map_err(|e| format!("{}: {}", path.display(), e))?;
        Ok(table)
    }

    fn validate(&self) -> Result<(), String> {
        if self.id_size != 2 && self.id_size != 4 {
            return Err(format!("id_size {} is not 2 or 4", self.id_size));
        }
        if self.id_offset + self.id_size > self.header_size {
            return Err(format!(
                "id field ({}+{}) does not fit in the {}-byte header",
                self.id_offset, self.id_size, self.header_size
            ));
        }
        if self.records.is_empty() {
            return Err("no records declared".to_string());
        }
        let mut seen = std::collections::HashSet::new();
        for r in &self.records {
            if !seen.insert(r.id) {
                return Err(format!("record id {} declared twice", r.id));
            }
            if r.channel.trim().is_empty() {
                return Err(format!("record id {} has no channel name", r.id));
            }
            if r.size == 0 {
                return Err(format!("channel '{}' has zero size", r.channel));
            }
        }
        parse_num_u32(&self.record_apid).ok_or(format!(
            "record_apid '{}' is not a number",
            self.record_apid
        ))?;
        for a in &self.skip_apids {
            parse_num_u32(a).ok_or(format!("skip_apids entry '{}' is not a number", a))?;
        }
        for sk in &self.skip {
            if !seen.insert(sk.id) {
                return Err(format!("skip id {} is also a record or skip id", sk.id));
            }
            if sk.layout.is_empty() {
                return Err(format!("skip '{}' has an empty layout", sk.channel));
            }
            for step in &sk.layout {
                match *step {
                    LayoutStep::Fixed { fixed: 0 } => {
                        return Err(format!("skip '{}' has a zero-length segment", sk.channel))
                    }
                    LayoutStep::Prefixed { prefixed } if !matches!(prefixed, 1 | 2 | 4) => {
                        return Err(format!(
                            "skip '{}' has a {}-byte length prefix (1, 2 or 4)",
                            sk.channel, prefixed
                        ))
                    }
                    _ => {}
                }
            }
        }
        check_byte_order(self.byte_order.as_deref())?;
        Ok(())
    }

    /// True when this table's record values are big-endian.
    pub fn big_endian(&self) -> bool {
        matches!(self.byte_order.as_deref(), Some("be"))
    }
}

/// A dictionary's byte_order stamp is evidence about the wire, so
/// only the two spellings the generators write are accepted: an
/// unrecognized value would silently decode as little-endian, which
/// is exactly the plausible-garbage failure the stamp exists to
/// prevent.
pub fn check_byte_order(stamp: Option<&str>) -> Result<(), String> {
    match stamp {
        None | Some("le") | Some("be") => Ok(()),
        Some(other) => Err(format!("byte_order '{}' is not \"le\" or \"be\"", other)),
    }
}

/// "0x" hex or decimal, surrounding whitespace ignored: the convention
/// of every number in target configuration and in command requests,
/// all read by this one parser. An all-digit string is decimal.
pub fn parse_num_u32(s: &str) -> Option<u32> {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        t.parse().ok()
    }
}

/* ----------------------------- Connect Init ----------------------------- */

/// A connect-time init sequence (`on_connect.json` in the target
/// config directory): named steps of raw bytes sent to the target,
/// in order, when its link comes up. The definition-level answer to
/// targets that emit nothing until a ground message enables their
/// downlink -- generator-emitted like every other artifact in the
/// directory, and opaque to zenith (sent, never interpreted).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectInit {
    pub on_connect: Vec<InitStepDef>,
}

/// One step: display/audit name, a wait before sending, hex bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InitStepDef {
    pub name: String,
    #[serde(default)]
    pub delay_ms: u64,
    pub hex: String,
    /// Provenance from the generator: the framework-level fields
    /// the hex was packed from, for humans reading the file. The
    /// hex is the contract; zenith never interprets this -- same
    /// split as a struct dict's layout_hash vs canonical_spec.
    #[serde(default)]
    pub definition: Option<serde_json::Value>,
}

/// Ceilings that keep a bad file from wedging a connect: a step may
/// wait at most this long, and the whole sequence must fit in it too.
pub const INIT_MAX_STEP_DELAY_MS: u64 = 60_000;
/// Steps are commands, not file transfers.
pub const INIT_MAX_STEP_BYTES: usize = 4096;
/// A sequence is bring-up, not a mission plan.
pub const INIT_MAX_STEPS: usize = 32;

impl ConnectInit {
    /// Load and validate. Errors (not warnings): a broken init file
    /// means a link that comes up half-armed, so the target refuses
    /// to load it at boot rather than discovering it at connect.
    pub fn load(path: &Path) -> Result<Self, String> {
        let content =
            std::fs::read_to_string(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        let init: ConnectInit =
            serde_json::from_str(&content).map_err(|e| format!("{}: {}", path.display(), e))?;
        init.validate()
            .map_err(|e| format!("{}: {}", path.display(), e))?;
        Ok(init)
    }

    fn validate(&self) -> Result<(), String> {
        if self.on_connect.len() > INIT_MAX_STEPS {
            return Err(format!(
                "{} steps exceeds the {} step ceiling",
                self.on_connect.len(),
                INIT_MAX_STEPS
            ));
        }
        for (i, step) in self.on_connect.iter().enumerate() {
            if step.name.trim().is_empty() {
                return Err(format!("step {} has no name", i));
            }
            if step.delay_ms > INIT_MAX_STEP_DELAY_MS {
                return Err(format!(
                    "step '{}' delay {}ms exceeds the {}ms ceiling",
                    step.name, step.delay_ms, INIT_MAX_STEP_DELAY_MS
                ));
            }
            let bytes = hex::decode(step.hex.trim())
                .map_err(|e| format!("step '{}' hex is invalid: {}", step.name, e))?;
            if bytes.is_empty() {
                return Err(format!("step '{}' has empty bytes", step.name));
            }
            if bytes.len() > INIT_MAX_STEP_BYTES {
                return Err(format!(
                    "step '{}' is {} bytes, over the {} byte ceiling",
                    step.name,
                    bytes.len(),
                    INIT_MAX_STEP_BYTES
                ));
            }
        }
        Ok(())
    }

    /// The decoded (name, delay, bytes) sequence for the link layer.
    /// Infallible after validate: load refuses files this would fail
    /// on.
    pub fn steps(&self) -> Vec<(String, u64, Vec<u8>)> {
        self.on_connect
            .iter()
            .filter_map(|s| {
                hex::decode(s.hex.trim())
                    .ok()
                    .map(|b| (s.name.clone(), s.delay_ms, b))
            })
            .collect()
    }

    /// Step names joined for audit details.
    pub fn step_names(&self) -> String {
        self.on_connect
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/* ----------------------------- Tests ----------------------------- */

#[cfg(test)]
mod tests {
    use super::*;

    /// @test The five block categories map from a read's index to the
    /// dictionary name and back; other indexes and struct kinds name no
    /// category.
    #[test]
    fn data_category_names_round_trip() {
        let names: Vec<&str> = (0..=4)
            .map(|i| DataCategory::from_index(i).unwrap().dict_name())
            .collect();
        assert_eq!(
            names,
            ["STATIC_PARAM", "TUNABLE_PARAM", "STATE", "INPUT", "OUTPUT"]
        );
        for (i, name) in names.iter().enumerate() {
            assert_eq!(
                DataCategory::from_dict_name(name),
                DataCategory::from_index(i as u8)
            );
        }
        assert_eq!(DataCategory::from_index(5), None);
        assert_eq!(DataCategory::from_dict_name("COMMAND"), None);
    }

    /// @test A quick command's payload loads from either key spelling
    /// (a generator emitting `payloadHex` must not lose it -- a sequence
    /// start button would silently send an empty payload) and serves
    /// back to the UI as `payload`.
    #[test]
    fn quick_command_payload_accepts_generator_spelling() {
        let cfg: CommandConfig = serde_json::from_str(
            r#"{"quickCommands": [
                {"label": "Seq 7 resume", "fullUid": "0x000500",
                 "opcode": "0x0510", "payloadHex": "0700"},
                {"label": "Legacy", "fullUid": "0x000000",
                 "opcode": "0x0001", "payload": "ab"}
            ], "components": {}}"#,
        )
        .unwrap();
        assert_eq!(cfg.quick_commands[0].payload.as_deref(), Some("0700"));
        assert_eq!(cfg.quick_commands[1].payload.as_deref(), Some("ab"));
        let served = serde_json::to_value(&cfg.quick_commands[0]).unwrap();
        assert_eq!(served["payload"], "0700");
    }

    /// @test Connect-init validation: a good sequence loads and
    /// decodes to (name, delay, bytes); bad hex, an empty name, an
    /// over-ceiling delay, and empty bytes each refuse with the
    /// step named -- load-time refusals so a connect can never come
    /// up half-armed on a broken file.
    #[test]
    fn connect_init_validates_each_rail() {
        let parse = |j: &str| -> Result<ConnectInit, String> {
            let ci: ConnectInit = serde_json::from_str(j).map_err(|e| e.to_string())?;
            ci.validate()?;
            Ok(ci)
        };

        let good = parse(
            r#"{"on_connect": [
                {"name": "enable", "hex": "1880c000"},
                {"name": "subscribe", "delay_ms": 250, "hex": "aabb"}
            ]}"#,
        )
        .unwrap();
        let steps = good.steps();
        assert_eq!(steps.len(), 2);
        assert_eq!(
            steps[0],
            ("enable".to_string(), 0, vec![0x18, 0x80, 0xC0, 0x00])
        );
        assert_eq!(steps[1], ("subscribe".to_string(), 250, vec![0xAA, 0xBB]));
        assert_eq!(good.step_names(), "enable, subscribe");

        let bad_hex = parse(r#"{"on_connect": [{"name": "x", "hex": "zz"}]}"#);
        assert!(bad_hex.unwrap_err().contains("'x' hex is invalid"));

        let no_name = parse(r#"{"on_connect": [{"name": "  ", "hex": "aa"}]}"#);
        assert!(no_name.unwrap_err().contains("no name"));

        let slow = parse(r#"{"on_connect": [{"name": "x", "delay_ms": 999999, "hex": "aa"}]}"#);
        assert!(slow.unwrap_err().contains("ceiling"));

        let empty = parse(r#"{"on_connect": [{"name": "x", "hex": ""}]}"#);
        assert!(empty.unwrap_err().contains("empty bytes"));
    }

    /// @test Constraint rails: min, max, step-from-min, and allowed
    /// sets each reject out-of-rail values and accept in-rail ones,
    /// matching the vehicle's semantics so the front door and the
    /// backstop agree.
    #[test]
    fn field_constraints_check_each_rail() {
        let c = |j: &str| serde_json::from_str::<FieldConstraints>(j).unwrap();

        let banded = c(r#"{"min": 0.0, "max": 10.0}"#);
        assert!(banded.check(5.0).is_ok());
        assert!(banded.check(-0.1).is_err());
        assert!(banded.check(10.1).is_err());

        let stepped = c(r#"{"min": 0.0, "step": 0.25}"#);
        assert!(stepped.check(0.75).is_ok());
        assert!(stepped.check(0.3).is_err());

        let allowed = c(r#"{"allowed": [1.0, 3.0, 5.0, 7.0]}"#);
        assert!(allowed.check(3.0).is_ok());
        assert!(allowed.check(2.0).is_err());
    }

    /// @test A float32 is on its step when an on-step value (min, or
    /// zero, plus a whole number of steps) is written as it, and the
    /// answer does not depend on how `min + k * step` rounds as doubles.
    /// With min -0.3 and step 0.1, zero is on the step although those
    /// doubles sum to 2.8e-17, and so is every tenth either side; 0.05
    /// and a value a ten-billionth off zero are not. With whole rails
    /// the test is exact: from -10^16 in threes the on-step values by
    /// zero are -1 and 2, so zero is off, though the doubles' product
    /// rounds and manufactures it; written as integers or as floats the
    /// rails answer alike. Past 2^24 a float32 stands for several whole
    /// numbers: 16777216 takes 16777216 and 16777217, neither a multiple
    /// of three, and 16777218 takes only itself, which is one. A step
    /// finer than the float32 spacing puts every value on it; a step
    /// that is not positive checks nothing.
    #[test]
    fn a_float32_step_holds_through_cancellation() {
        let c = |j: &str| serde_json::from_str::<FieldConstraints>(j).unwrap();
        let cases: [(&str, &[f32], &[f32]); 9] = [
            (
                r#"{"min": -0.3, "step": 0.1}"#,
                &[0.0, -0.0, -0.3, -0.2, -0.1, 0.1, 0.2, 0.3, 1.0, 12.5],
                &[0.05, -0.25, 1e-10, -1e-10, 0.15],
            ),
            (
                r#"{"min": 0.1, "step": 0.2}"#,
                &[0.1, 0.3, 0.5, 0.7, 100.1],
                &[0.2, 0.4, 100.2],
            ),
            (
                r#"{"min": -1.5, "step": 0.5}"#,
                &[0.0, -1.5, 2.0],
                &[0.25, -1.25],
            ),
            (
                r#"{"min": -10000000000000000.0, "step": 3.0}"#,
                &[-1.0, 2.0, 5.0, -4.0],
                &[0.0, 1.0, 3.0, -2.0],
            ),
            (
                r#"{"min": -10000000000000000, "step": 3}"#,
                &[-1.0, 2.0, 5.0, -4.0],
                &[0.0, 1.0, 3.0, -2.0],
            ),
            (
                r#"{"step": 3}"#,
                &[0.0, 3.0, -6.0, 16777218.0, 16777212.0],
                &[1.0, 0.5, 16777216.0, 16777214.0],
            ),
            (r#"{"step": 7}"#, &[1e10, -1e10, 7.0], &[1.0, 8.0]),
            (
                r#"{"step": 0.1}"#,
                &[1000.1, 100000.1, 0.0],
                &[1000.15, 0.15],
            ),
            (r#"{"min": 2, "step": 0}"#, &[2.0, 2.5, 1e30], &[]),
        ];
        let mut wrong = Vec::new();
        for (rails, on, off) in cases {
            let checked = c(rails);
            for (values, expected) in [(on, true), (off, false)] {
                for &v in values {
                    if checked.check_single(v).is_ok() != expected {
                        wrong.push(format!("{rails} {v:e}: expected on step {expected}"));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// @test Whole-number rails stay exact to the end of the float32
    /// range, and a rail beyond it is refused, never guessed at. From
    /// -2^127 in threes the on-step values by zero are -2 and 1, so
    /// zero is off its step however many steps away the minimum lies;
    /// from the most negative float32, a multiple of three, zero is on.
    /// A step of 2^110 takes its multiples and nothing between them, a
    /// step of 2^127 takes zero and 2^127 either side and not the
    /// largest float32, which stops short of 2^128. With a minimum or a
    /// step at or past 2^128 every value is refused, the refusal saying
    /// why; such a minimum with no step, or a step that is not
    /// positive, still checks nothing.
    #[test]
    fn a_float32_step_is_exact_to_the_end_of_its_range() {
        let c = |j: &str| serde_json::from_str::<FieldConstraints>(j).unwrap();
        let two = |power: i32| 2f32.powi(power);
        let from_2_127 = r#"{"min": -1.7014118346046923e38, "step": 3}"#;
        let by_2_110 = r#"{"step": 1.2980742146337069e33}"#;
        let by_2_127 = r#"{"step": 1.7014118346046923e38}"#;
        let from_2_128 = r#"{"min": -3.4028236692093846e38, "step": 3}"#;
        let by_2_128 = r#"{"step": 3.4028236692093846e38}"#;
        let rail = |n: &Option<serde_json::Number>| n.as_ref().and_then(|n| n.as_f64());
        assert_eq!(rail(&c(from_2_127).min), Some(-(2f64.powi(127))));
        assert_eq!(rail(&c(by_2_110).step), Some(2f64.powi(110)));
        assert_eq!(rail(&c(by_2_127).step), Some(2f64.powi(127)));
        assert_eq!(rail(&c(from_2_128).min), Some(-(2f64.powi(128))));
        assert_eq!(rail(&c(by_2_128).step), Some(2f64.powi(128)));

        let cases: Vec<(&str, Vec<f32>, Vec<f32>)> = vec![
            (
                from_2_127,
                vec![1.0, -2.0, 4.0, -5.0, -two(127), two(127)],
                vec![0.0, -0.0, -1.0, 2.0, 3.0, 0.5],
            ),
            (
                r#"{"min": -3.4028234663852886e38, "step": 3}"#,
                vec![0.0, 3.0, -6.0, f32::MAX, f32::MIN],
                vec![1.0, -1.0, 2.0],
            ),
            (
                by_2_110,
                vec![0.0, two(110), -two(110), two(125), -two(125)],
                vec![1.0, two(109), 3.0 * two(109), two(125) + two(102)],
            ),
            (
                by_2_127,
                vec![0.0, two(127), -two(127)],
                vec![1.0, two(126), two(127) + two(104), f32::MAX, f32::MIN],
            ),
        ];
        let mut wrong = Vec::new();
        for (rails, on, off) in cases {
            let checked = c(rails);
            for (values, expected) in [(on, true), (off, false)] {
                for v in values {
                    if checked.check_single(v).is_ok() != expected {
                        wrong.push(format!("{rails} {v:e}: expected on step {expected}"));
                    }
                }
            }
        }
        // Each value lies at or above its minimum, so the step decides.
        let anywhere = [0.0, 1.0, 3.0, -two(127), f32::MAX];
        let refused: [(&str, &[f32]); 5] = [
            (from_2_128, &anywhere),
            (by_2_128, &anywhere),
            (r#"{"min": -1e300, "step": 3}"#, &anywhere),
            (r#"{"min": -1e300, "step": 0.1}"#, &anywhere),
            (
                r#"{"min": -0.3, "step": 1e300}"#,
                &[-0.3, 0.0, 1.0, f32::MAX],
            ),
        ];
        for (rails, values) in refused {
            for &v in values {
                match c(rails).check_single(v) {
                    Err(reason) if reason.contains("beyond any float32") => {}
                    other => wrong.push(format!("{rails} {v:e}: not refused as beyond: {other:?}")),
                }
            }
        }
        for rails in [
            r#"{"min": -3.4028236692093846e38}"#,
            r#"{"min": -3.4028236692093846e38, "step": 0}"#,
        ] {
            if let Err(reason) = c(rails).check_single(1.5) {
                wrong.push(format!("{rails} 1.5: refused: {reason}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// @test A step with a fraction leaves a tie to the even float32,
    /// as a whole step does. With min 16777217 and step 33554432.5 the
    /// only on-step value near is the min itself, halfway between the
    /// float32s 16777216 (last bit even) and 16777218 (odd): written to
    /// a float32 it becomes 16777216, so that is on its step and
    /// 16777218 is not, though the min lies no further from it. The
    /// same holds below zero (min -16777219, between -16777220, even,
    /// and -16777218) and where float32s lie four apart (min 33554434).
    /// Nothing is undecided there: the min is whole and no step is
    /// taken. Where the rails do leave the tie undecided (min 0.5 and
    /// step 16777216.5 reach 16777217 only as nearly as their doubles
    /// say), both neighbours stay on the step.
    #[test]
    fn a_fractional_float32_step_leaves_a_tie_to_the_even_neighbour() {
        let c = |j: &str| serde_json::from_str::<FieldConstraints>(j).unwrap();
        let even = |v: f32| v.to_bits() & 1 == 0;
        assert!(even(16777216.0) && !even(16777218.0) && even(16777220.0));
        assert!(even(33554432.0) && !even(33554436.0));
        // Rails, the values on their step, the values off it.
        let cases: [(&str, &[f32], &[f32]); 4] = [
            (
                r#"{"min": 16777217, "step": 33554432.5}"#,
                &[16777216.0],
                &[16777218.0, 16777220.0],
            ),
            (
                r#"{"min": -16777219, "step": 33554432.5}"#,
                &[-16777220.0],
                &[-16777218.0, -16777216.0],
            ),
            (
                r#"{"min": 33554434, "step": 1000000000.5}"#,
                &[33554432.0],
                &[33554436.0, 33554440.0],
            ),
            (
                r#"{"min": 0.5, "step": 16777216.5}"#,
                &[16777216.0, 16777218.0, 0.5],
                &[16777220.0, 1.0],
            ),
        ];
        let mut wrong = Vec::new();
        for (rails, on, off) in cases {
            let checked = c(rails);
            for &v in on {
                if let Err(reason) = checked.check_single(v) {
                    wrong.push(format!("{rails} {v}: refused: {reason}"));
                }
            }
            for &v in off {
                match checked.check_single(v) {
                    Err(reason) if reason.contains("not on step") => {}
                    other => wrong.push(format!("{rails} {v}: not off its step: {other:?}")),
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// @test The tie rule of a step with a fraction, at each end of a
    /// float32's reach, either side of zero, for an even and an odd
    /// float32: eight cases, asked of the helper itself because a min
    /// above an odd float32 refuses it before its step is looked at.
    /// 16777217 is the tie between 16777216 (even) and 16777218 (odd),
    /// 16777219 the tie between 16777218 and 16777220 (even). With
    /// nothing undecided the even float32 takes the tie at either end
    /// and the odd one takes neither; with the base undecided by any
    /// amount the odd one takes both, and a value one float32 further
    /// off stays outside.
    #[test]
    fn a_fractional_step_tie_goes_to_the_even_float32_at_either_end() {
        let rail = |held: f64, undecided: f64| HeldRail {
            held,
            left_out: 0.0,
            undecided,
        };
        let step = rail(33554432.5, 0.0);
        let exactly = |base: f64, v: f32| on_fractional_step(v, step, rail(base, 0.0));
        let nearly = |base: f64, v: f32| on_fractional_step(v, step, rail(base, 1e-9));
        // The tie, the float32 that takes it, the one that does not.
        let ties: [(f64, f32, f32); 4] = [
            (16777217.0, 16777216.0, 16777218.0),
            (16777219.0, 16777220.0, 16777218.0),
            (-16777217.0, -16777216.0, -16777218.0),
            (-16777219.0, -16777220.0, -16777218.0),
        ];
        for (tie, even, odd) in ties {
            assert_eq!(even.to_bits() & 1, 0, "{even}");
            assert_eq!(odd.to_bits() & 1, 1, "{odd}");
            assert_eq!(tie as f32, even, "{tie} is written as {even}");
            assert!(exactly(tie, even), "{even} takes the tie at {tie}");
            assert!(!exactly(tie, odd), "{odd} leaves the tie at {tie}");
            assert!(nearly(tie, even), "{even} with {tie} undecided");
            assert!(nearly(tie, odd), "{odd} with {tie} undecided");
            let beyond = odd + (odd - even);
            assert!(!nearly(tie, beyond), "{beyond} is not near {tie}");
        }
    }

    /// @test An integer rail past 2^53 keeps its last digits for a
    /// float32, though no double holds them. M = 2^62 + 2^38 is the tie
    /// between the float32s 2^62 (even) and 2^62 + 2^39 (odd), and the
    /// double nearest M - 1, M and M + 1 alike. Under a step with a
    /// fraction too large to bring another on-step value near, a min
    /// of M - 1 is written as the lower float32, M as the lower (the
    /// tie, to the even one) and M + 1 as the upper: that float32 is
    /// on its step and the other, and the next float32 up, are refused.
    /// The same below zero. The min, max and allowed rails round the
    /// integer itself the same way: min M + 1 refuses 2^62, max M + 1
    /// takes 2^62 + 2^39, and an allowed M + 1 is that float32 alone. A
    /// step that long keeps its digits too: from -0.5, a step of M + 1
    /// reaches the upper float32 and a step of M - 1 the lower.
    #[test]
    fn a_float32_meets_an_integer_rail_exactly_past_what_a_double_holds() {
        let c = |j: String| serde_json::from_str::<FieldConstraints>(&j).unwrap();
        const M: i64 = (1 << 62) + (1 << 38);
        assert_eq!((M - 1) as f64, M as f64);
        assert_eq!((M + 1) as f64, M as f64);
        let lower = 2f32.powi(62);
        let upper = f32::from_bits(lower.to_bits() + 1);
        let next = f32::from_bits(lower.to_bits() + 2);
        assert_eq!((lower.to_bits() & 1, upper.to_bits() & 1), (0, 1));
        assert_eq!(f64::from(lower) + f64::from(upper), 2.0 * M as f64);

        let mut wrong = Vec::new();
        let mut expect = |rails: String, v: f32, inside: bool| {
            if c(rails.clone()).check_single(v).is_ok() != inside {
                wrong.push(format!("{rails} {v:e}: expected inside {inside}"));
            }
        };
        // The min, and which of the two float32s it is written as. The
        // step rule is asked on its own as well, since the min rule
        // refuses some of these first.
        let step = serde_json::Number::from_f64(4503599627370495.5).unwrap();
        let mut off_step = Vec::new();
        for (min, written) in [(M - 1, lower), (M, lower), (M + 1, upper)] {
            for sign in [1i64, -1] {
                let rails = format!(r#"{{"min": {}, "step": {step}}}"#, sign * min);
                let base = serde_json::Number::from(sign * min);
                for v in [lower, upper, next] {
                    expect(rails.clone(), sign as f32 * v, v == written);
                    if on_single_step(sign as f32 * v, &step, &base) != Some(v == written) {
                        off_step.push(format!(
                            "{base} {v:e}: step rule, expected {}",
                            v == written
                        ));
                    }
                }
            }
        }
        // The same for a step too long for its double: from -0.5, one
        // step of M + 1 lands above the tie and one of M - 1 below it.
        for (step, written) in [(M - 1, lower), (M + 1, upper)] {
            let rails = format!(r#"{{"min": -0.5, "step": {step}}}"#);
            for v in [lower, upper, next] {
                expect(rails.clone(), v, v == written);
            }
            expect(rails, -0.5, true);
        }
        for sign in [1i64, -1] {
            let (m, s) = (sign * (M + 1), sign as f32);
            // Below zero the two float32s swap sides of the rail.
            expect(format!(r#"{{"min": {m}}}"#), s * lower, sign < 0);
            expect(format!(r#"{{"min": {m}}}"#), s * upper, true);
            expect(format!(r#"{{"max": {m}}}"#), s * upper, true);
            expect(format!(r#"{{"max": {m}}}"#), s * next, sign < 0);
            expect(format!(r#"{{"allowed": [{m}]}}"#), s * upper, true);
            expect(format!(r#"{{"allowed": [{m}]}}"#), s * lower, false);
        }
        wrong.extend(off_step);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// @test The step test keeps every part of an on-step value up to
    /// the comparison with the ends of the float32's reach. M = 2^62 +
    /// 2^38 is the tie between the float32s 2^62 (even) and 2^62 + 2^39
    /// (odd). From a min of 2^-20, one step of M lands 2^-20 above the
    /// tie, far more than the min's own doubt (2^-73) and far less than
    /// a double at that size shows (2^38 + 2^-20 reads as 2^38): the
    /// on-step value is written as the upper float32, which is on its
    /// step, and the lower is not. From -2^-20 it is the other way
    /// round. Below zero the step rule alone is asked, since the min
    /// refuses those values first. A step of M + 1, one more than its
    /// double holds, lands above the tie from -2^-20, and from
    /// -1 + 2^-20, where the 1 its double left out cancels the min's
    /// and leaves 2^-20.
    #[test]
    fn a_float32_step_keeps_a_small_remainder_to_the_end() {
        const M: i64 = (1 << 62) + (1 << 38);
        let tiny = 2f64.powi(-20);
        assert_eq!(format!("{tiny}"), "0.00000095367431640625");
        let lower = 2f32.powi(62);
        let upper = f32::from_bits(lower.to_bits() + 1);
        let next = f32::from_bits(lower.to_bits() + 2);
        assert_eq!(f64::from(lower) + f64::from(upper), 2.0 * M as f64);
        // The min, the step, the value, then whether the step rule
        // takes it and whether the whole check does.
        let rows: [(f64, i64, f32, bool, bool); 16] = [
            (tiny, M, lower, false, false),
            (tiny, M, upper, true, true),
            (tiny, M, next, false, false),
            (tiny, M, -lower, true, false),
            (tiny, M, -upper, false, false),
            (tiny, M, -next, false, false),
            (-tiny, M, lower, true, true),
            (-tiny, M, upper, false, false),
            (-tiny, M, next, false, false),
            (-tiny, M, -lower, false, false),
            (-tiny, M, -upper, true, false),
            (-tiny, M, -next, false, false),
            (-tiny, M + 1, lower, false, false),
            (-tiny, M + 1, upper, true, true),
            (-1.0 + tiny, M + 1, lower, false, false),
            (-1.0 + tiny, M + 1, upper, true, true),
        ];
        let mut wrong = Vec::new();
        for (min, step, v, on_step, inside) in rows {
            let base = serde_json::Number::from_f64(min).unwrap();
            let rails: FieldConstraints =
                serde_json::from_str(&format!(r#"{{"min": {base}, "step": {step}}}"#)).unwrap();
            assert_eq!(
                rails.min,
                Some(base.clone()),
                "the min reads back as written"
            );
            let step = serde_json::Number::from(step);
            if on_single_step(v, &step, &base) != Some(on_step) {
                wrong.push(format!(
                    "min {base} step {step} {v:e}: step rule, expected {on_step}"
                ));
            }
            if rails.check_single(v).is_ok() != inside {
                wrong.push(format!(
                    "min {base} step {step} {v:e}: check, expected {inside}"
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// @test The sign of a sum of doubles is exact where adding them in
    /// order is not: a part below the last place of the rest decides
    /// (2^38 + 2^-20 - 2^38 is above zero, in any order), terms that
    /// cancel leave zero, a single low bit survives a cancellation at
    /// the top of the range, and the sign follows the largest part left
    /// whatever the order the terms come in.
    #[test]
    fn the_sign_of_a_sum_is_exact() {
        use std::cmp::Ordering::{Equal, Greater, Less};
        let (big, tiny) = (2f64.powi(38), 2f64.powi(-20));
        assert_eq!(big + tiny - big, 0.0, "plain addition loses the tiny part");
        assert_eq!(sum_sign([big, tiny, -big]), Greater);
        assert_eq!(sum_sign([tiny, big, -big]), Greater);
        assert_eq!(sum_sign([-big, big, -tiny]), Less);
        assert_eq!(sum_sign([big, -tiny, -big]), Less);
        assert_eq!(sum_sign([big, tiny, -big, -tiny]), Equal);
        assert_eq!(sum_sign([0.0, -0.0, 0.0]), Equal);
        assert_eq!(sum_sign::<0>([]), Equal);
        let top = 2f64.powi(127);
        let least = f64::from_bits(1);
        assert_eq!(sum_sign([top, -1.0, least, 1.0, -top]), Greater);
        assert_eq!(sum_sign([top, -1.0, -least, 1.0, -top]), Less);
        assert_eq!(sum_sign([top, 0.1, 0.2, -0.3, -top]), Greater);
        assert_eq!(0.1 + 0.2 - 0.3, 5.551115123125783e-17);
        // Nine terms, the count the step test uses, in a few orders.
        let nine = [top, tiny, -1.5, big, least, -big, 1.5, -tiny, -top];
        for turn in 0..9 {
            let mut turned = nine;
            turned.rotate_left(turn);
            assert_eq!(sum_sign(turned), Greater, "turned by {turn}");
            turned.reverse();
            assert_eq!(sum_sign(turned), Greater, "turned by {turn}, reversed");
        }
    }

    /// @test An integer meets its rails exactly, past where an f64 is
    /// exact (2^53 = 9007199254740992): integer rails at 2^53 + 1 and
    /// 2^53 + 3, which round to 2^53 and 2^53 + 4 as floats, refuse the
    /// value one beyond each; an allowed set and a whole step compare
    /// exactly there too. A rail with a fraction bounds as the real
    /// number it is, whole rails written as floats count as whole, the
    /// 64-bit limits pass their own rails, and a fractional step takes
    /// the float rule.
    #[test]
    fn integer_values_meet_their_rails_exactly() {
        let c = |j: &str| serde_json::from_str::<FieldConstraints>(j).unwrap();
        const P53: i128 = 9_007_199_254_740_992;
        // Rails, then (value, whether it is in) rows.
        let cases: Vec<(&str, Vec<(i128, bool)>)> = vec![
            (
                r#"{"min": 9007199254740993, "max": 9007199254740995}"#,
                vec![
                    (P53, false),
                    (P53 + 1, true),
                    (P53 + 3, true),
                    (P53 + 4, false),
                ],
            ),
            (
                r#"{"allowed": [9007199254740993]}"#,
                vec![(P53, false), (P53 + 1, true)],
            ),
            (
                r#"{"min": 1, "step": 2}"#,
                vec![(P53 + 1, true), (P53 + 2, false)],
            ),
            (
                r#"{"min": -2.5, "max": 2.5}"#,
                vec![(-3, false), (-2, true), (2, true), (3, false)],
            ),
            (r#"{"min": 0.0, "step": 3.0}"#, vec![(9, true), (10, false)]),
            (
                r#"{"min": -9223372036854775808, "max": 18446744073709551615}"#,
                vec![
                    (i64::MIN.into(), true),
                    (u64::MAX.into(), true),
                    (i128::from(u64::MAX) + 1, false),
                    (i128::from(i64::MIN) - 1, false),
                ],
            ),
            (r#"{"step": 0.5}"#, vec![(7, true)]),
        ];
        let mut wrong = Vec::new();
        for (rails, rows) in cases {
            let rails_def = c(rails);
            for (v, inside) in rows {
                let verdict = rails_def.check_integer(v);
                if verdict.is_ok() != inside {
                    wrong.push(format!("{rails} {v}: {verdict:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "rails judged otherwise: {wrong:#?}");
        assert_eq!(
            c(r#"{"min": 9007199254740993}"#).check_integer(P53),
            Err("9007199254740992 below min 9007199254740993".to_string())
        );
        assert_eq!(
            c(r#"{"allowed": [1, 9007199254740993]}"#).check_integer(2),
            Err("2 not in allowed set [1, 9007199254740993]".to_string())
        );
    }
}

#[cfg(test)]
mod nested_tests {
    use super::*;

    fn f(name: &str, ty: &str, off: usize, sz: usize) -> FieldDef {
        FieldDef {
            name: name.to_string(),
            field_type: ty.to_string(),
            offset: off,
            size: sz,
            value: serde_json::Value::Null,
            element_type: None,
            dims: None,
            constraints: None,
            struct_ref: None,
            enum_ref: None,
        }
    }

    /// @test A nested field spanning multiple fragment instances
    /// expands to indexed leaves at payload-absolute offsets, and a
    /// fragment containing its own nested field expands one level
    /// deeper; two levels is the most: a nested field met at the third
    /// level stays one opaque field under its full path.
    #[test]
    fn nested_fields_expand_to_absolute_leaves() {
        let sub = StructDef {
            category: "STRUCT".to_string(),
            size: 4,
            opcode: None,
            fields: vec![f("a", "uint", 0, 2), f("b", "uint", 2, 2)],
            layout_hash: None,
            canonical_spec: None,
            packed: Some(true),
        };
        let mut inner_ref = f("pair", "nested", 2, 4);
        inner_ref.struct_ref = Some("Sub".to_string());
        let deep = StructDef {
            category: "STRUCT".to_string(),
            size: 6,
            opcode: None,
            fields: vec![f("x", "uint", 0, 2), inner_ref],
            layout_hash: None,
            canonical_spec: None,
            packed: None,
        };

        let mut top_ref = f("subs", "nested", 4, 8);
        top_ref.struct_ref = Some("Sub".to_string());
        let top = StructDef {
            category: "TUNABLE_PARAM".to_string(),
            size: 12,
            opcode: None,
            fields: vec![f("hdr", "uint", 0, 4), top_ref],
            layout_hash: None,
            canonical_spec: None,
            packed: None,
        };
        let mut deep_ref = f("d", "nested", 0, 6);
        deep_ref.struct_ref = Some("Deep".to_string());
        let two_level = StructDef {
            category: "TUNABLE_PARAM".to_string(),
            size: 6,
            opcode: None,
            fields: vec![deep_ref],
            layout_hash: None,
            canonical_spec: None,
            packed: None,
        };

        // Three levels: ThreeLevel.outer -> Outer.mid -> Mid.deepest,
        // whose fragment would be a third expansion.
        let one_ref = |name: &str, frag: &str| {
            let mut r = f(name, "nested", 0, 2);
            r.struct_ref = Some(frag.to_string());
            StructDef {
                category: "STRUCT".to_string(),
                size: 2,
                opcode: None,
                fields: vec![r],
                layout_hash: None,
                canonical_spec: None,
                packed: None,
            }
        };
        let leaf = StructDef {
            category: "STRUCT".to_string(),
            size: 2,
            opcode: None,
            fields: vec![f("z", "uint", 0, 2)],
            layout_hash: None,
            canonical_spec: None,
            packed: None,
        };
        let three_level = one_ref("outer", "Outer");

        let dict = ComponentDict {
            component: "C".to_string(),
            byte_order: None,
            structs: HashMap::from([
                ("Sub".to_string(), sub),
                ("Deep".to_string(), deep),
                ("Top".to_string(), top.clone()),
                ("TwoLevel".to_string(), two_level.clone()),
                ("Outer".to_string(), one_ref("mid", "Mid")),
                ("Mid".to_string(), one_ref("deepest", "Leaf")),
                ("Leaf".to_string(), leaf),
            ]),
            enums: HashMap::new(),
            capabilities: Vec::new(),
        };

        // 8 bytes of nested = 2 instances of the 4-byte fragment.
        let out = expanded_fields(&dict, &top.fields, 0);
        let names: Vec<(&str, usize)> = out.iter().map(|x| (x.name.as_str(), x.offset)).collect();
        assert_eq!(
            names,
            vec![
                ("hdr", 0),
                ("subs[0].a", 4),
                ("subs[0].b", 6),
                ("subs[1].a", 8),
                ("subs[1].b", 10),
            ]
        );

        // Two levels expand; the innermost nested at depth 2 stays as
        // its fragment leaves (d.pair -> a/b), proving the recursion.
        let out = expanded_fields(&dict, &two_level.fields, 0);
        let names: Vec<(&str, usize)> = out.iter().map(|x| (x.name.as_str(), x.offset)).collect();
        assert_eq!(names, vec![("d.x", 0), ("d.pair.a", 2), ("d.pair.b", 4)]);

        let out = expanded_fields(&dict, &three_level.fields, 0);
        let names: Vec<(&str, &str)> = out
            .iter()
            .map(|x| (x.name.as_str(), x.field_type.as_str()))
            .collect();
        assert_eq!(names, vec![("outer.mid.deepest", "nested")]);
    }

    /// @test Parameter decode over a synthetic dictionary. A fixed block
    /// decodes each field by its declared (type, size), little-endian --
    /// unsigned, signed and float widths, both float spellings, a uint64
    /// as its decimal text -- with a nested field read as its fragment's
    /// leaves, a type no numeric arm reads as hex, and a field past the
    /// data left out. A header +
    /// entries block of 1 + 2N bytes decodes as the header whose count
    /// field equals N, then its N entries; a length no (header, entry)
    /// pair explains, or another category, decodes as nothing.
    #[test]
    fn parameter_blocks_decode_by_the_dictionary() {
        let mut pair_ref = f("pair", "nested", 46, 4);
        pair_ref.struct_ref = Some("Pair".to_string());
        let tunable = |size: usize, fields: Vec<FieldDef>| StructDef {
            category: "TUNABLE_PARAM".to_string(),
            size,
            opcode: None,
            fields,
            layout_hash: None,
            canonical_spec: None,
            packed: None,
        };
        let pair = StructDef {
            category: "STRUCT".to_string(),
            ..tunable(4, vec![f("lo", "uint", 0, 2), f("hi", "uint", 2, 2)])
        };
        let gain = tunable(
            54,
            vec![
                f("u8", "uint", 0, 1),
                f("u16", "uint", 1, 2),
                f("u32", "uint", 3, 4),
                f("u64", "uint", 7, 8),
                f("i8", "int", 15, 1),
                f("i16", "int", 16, 2),
                f("i32", "int", 18, 4),
                f("f32", "float", 22, 4),
                f("f64", "float", 26, 8),
                f("d64", "double", 34, 8),
                f("tag", "string", 42, 4),
                pair_ref,
                f("late", "uint", 50, 4),
            ],
        );
        let comp = |name: &str, structs: Vec<(&str, StructDef)>| ComponentDict {
            component: name.to_string(),
            byte_order: None,
            structs: structs
                .into_iter()
                .map(|(n, s)| (n.to_string(), s))
                .collect(),
            enums: HashMap::new(),
            capabilities: Vec::new(),
        };
        let dicts = StructDictionary {
            components: HashMap::from([
                (
                    "Gain".to_string(),
                    comp("Gain", vec![("Gains", gain), ("Pair", pair)]),
                ),
                (
                    "Ctl".to_string(),
                    comp(
                        "Ctl",
                        vec![
                            ("Header", tunable(1, vec![f("count", "uint", 0, 1)])),
                            ("Entry", tunable(2, vec![f("a", "uint", 0, 2)])),
                        ],
                    ),
                ),
            ]),
        };

        let mut data = vec![200u8];
        data.extend_from_slice(&0x1234u16.to_le_bytes());
        data.extend_from_slice(&70_000u32.to_le_bytes());
        data.extend_from_slice(&(1u64 << 40).to_le_bytes());
        data.extend_from_slice(&(-5i8).to_le_bytes());
        data.extend_from_slice(&(-300i16).to_le_bytes());
        data.extend_from_slice(&(-70_000i32).to_le_bytes());
        data.extend_from_slice(&1.5f32.to_le_bytes());
        data.extend_from_slice(&(-0.25f64).to_le_bytes());
        data.extend_from_slice(&2.0f64.to_le_bytes());
        data.extend_from_slice(b"abcd");
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&2u16.to_le_bytes());
        // 50 bytes: `late` (50..54) lies past the data.
        assert_eq!(data.len(), 50);
        assert_eq!(
            dicts.decode_payload("Gain", "Gains", &data),
            Some(serde_json::json!({
                "u8": 200, "u16": 0x1234, "u32": 70_000, "u64": (1u64 << 40).to_string(),
                "i8": -5, "i16": -300, "i32": -70_000,
                "f32": 1.5, "f64": -0.25, "d64": 2.0,
                "tag": "61626364", "pair.lo": 1, "pair.hi": 2,
            }))
        );
        assert_eq!(dicts.decode_payload("Gain", "Nope", &data), None);

        let table = [3u8, 1, 0, 2, 0, 3, 1];
        assert_eq!(
            dicts.decode_variable_length_for("TUNABLE_PARAM", &table, Some("Ctl")),
            Some((
                "Ctl".to_string(),
                "Header".to_string(),
                "Entry".to_string(),
                serde_json::json!({
                    "header": {"count": 3},
                    "entries": [{"a": 1}, {"a": 2}, {"a": 259}],
                })
            ))
        );
        assert_eq!(
            dicts.decode_variable_length_for("TUNABLE_PARAM", &[2, 1, 0, 9], Some("Ctl")),
            None,
            "1 + 2N fits no 4-byte block"
        );
        assert_eq!(
            dicts.decode_variable_length_for("STATE", &table, Some("Ctl")),
            None
        );
    }

    /// @test Parameter values decode by their type in their dictionary's
    /// byte order: a bool reads as a number and an int64 as its decimal
    /// text, neither as hex, and a big-endian dictionary's fields read
    /// big-endian, in a fixed block and in a header + entries block
    /// alike. The same values stamped little-endian decode the same
    /// under a little-endian dictionary, stamped or not.
    #[test]
    fn parameter_values_decode_by_type_in_the_dictionary_byte_order() {
        let tunable = |size: usize, fields: Vec<FieldDef>| StructDef {
            category: "TUNABLE_PARAM".to_string(),
            size,
            opcode: None,
            fields,
            layout_hash: None,
            canonical_spec: None,
            packed: None,
        };
        let dicts = |byte_order: Option<&str>| StructDictionary {
            components: HashMap::from([(
                "Wide".to_string(),
                ComponentDict {
                    component: "Wide".to_string(),
                    byte_order: byte_order.map(str::to_string),
                    structs: HashMap::from([
                        (
                            "Params".to_string(),
                            tunable(
                                24,
                                vec![
                                    f("wide", "int", 0, 8),
                                    f("flag", "bool", 8, 1),
                                    f("tiny", "int", 9, 1),
                                    f("short", "uint", 10, 2),
                                    f("word", "int", 12, 4),
                                    f("ratio", "float", 16, 4),
                                    f("count", "uint", 20, 4),
                                ],
                            ),
                        ),
                        ("Header".to_string(), tunable(2, vec![f("n", "uint", 0, 2)])),
                        ("Entry".to_string(), tunable(4, vec![f("v", "int", 0, 4)])),
                    ]),
                    enums: HashMap::new(),
                    capabilities: Vec::new(),
                },
            )]),
        };
        // The block's values, each field's bytes in the given order.
        let block = |big_endian: bool| {
            let mut out = Vec::new();
            for le in [
                &(-2i64).to_le_bytes()[..],
                &[1],
                &(-5i8).to_le_bytes(),
                &0x1234u16.to_le_bytes(),
                &(-100_000i32).to_le_bytes(),
                &1.5f32.to_le_bytes(),
                &0x0102_0304u32.to_le_bytes(),
            ] {
                let mut bytes = le.to_vec();
                if big_endian {
                    bytes.reverse();
                }
                out.extend(bytes);
            }
            out
        };
        let values = Some(serde_json::json!({
            "wide": "-2", "flag": 1, "tiny": -5, "short": 0x1234,
            "word": -100_000, "ratio": 1.5, "count": 0x0102_0304,
        }));

        let mut wrong = Vec::new();
        for (stamp, big_endian) in [(None, false), (Some("le"), false), (Some("be"), true)] {
            let decoded = dicts(stamp).decode_payload("Wide", "Params", &block(big_endian));
            if decoded != values {
                wrong.push(format!("{stamp:?}: {decoded:?}"));
            }
        }

        let mut table = 2u16.to_be_bytes().to_vec();
        table.extend((-1i32).to_be_bytes());
        table.extend(7i32.to_be_bytes());
        let decoded =
            dicts(Some("be")).decode_variable_length_for("TUNABLE_PARAM", &table, Some("Wide"));
        let header_and_entries = Some((
            "Wide".to_string(),
            "Header".to_string(),
            "Entry".to_string(),
            serde_json::json!({
                "header": {"n": 2},
                "entries": [{"v": -1}, {"v": 7}],
            }),
        ));
        if decoded != header_and_entries {
            wrong.push(format!("be header and entries: {decoded:?}"));
        }
        assert!(
            wrong.is_empty(),
            "decoded otherwise than stamped: {wrong:#?}"
        );
    }

    /// @test An 8-byte integer reads as a string holding its exact
    /// decimal value, so a browser's JSON.parse, which rounds a number
    /// past 2^53, keeps it: int64 and uint64 at 2^53 + 1, the signed
    /// limits and the unsigned maximum, in either byte order, stamped or
    /// not, as the read's own text shows them. A header whose entry count
    /// is a uint64 still pairs with its entries.
    #[test]
    fn eight_byte_integers_read_as_their_exact_decimal_text() {
        // A component of tunable blocks, each (name, size, fields).
        let component =
            |name: &str, byte_order: Option<&str>, blocks: Vec<(&str, usize, Vec<FieldDef>)>| {
                let structs = blocks.into_iter().map(|(block, size, fields)| {
                    let sdef = StructDef {
                        category: "TUNABLE_PARAM".to_string(),
                        size,
                        opcode: None,
                        fields,
                        layout_hash: None,
                        canonical_spec: None,
                        packed: None,
                    };
                    (block.to_string(), sdef)
                });
                let dict = ComponentDict {
                    component: name.to_string(),
                    byte_order: byte_order.map(str::to_string),
                    structs: structs.collect(),
                    enums: HashMap::new(),
                    capabilities: Vec::new(),
                };
                (name.to_string(), dict)
            };
        // A fixed block, and a header + entries table in a component of
        // its own, so no other block can pair with its entries.
        let dicts = |byte_order: Option<&str>| StructDictionary {
            components: HashMap::from([
                component(
                    "Wide",
                    byte_order,
                    vec![(
                        "Params",
                        16,
                        vec![f("i", "int", 0, 8), f("u", "uint", 8, 8)],
                    )],
                ),
                component(
                    "Table",
                    byte_order,
                    vec![
                        ("Header", 8, vec![f("n", "uint", 0, 8)]),
                        ("Entry", 12, vec![f("v", "int", 0, 8), f("w", "uint", 8, 4)]),
                    ],
                ),
            ]),
        };
        // Each value's bytes in the given order.
        let ordered = |le: [u8; 8], big_endian: bool| {
            let mut bytes = le.to_vec();
            if big_endian {
                bytes.reverse();
            }
            bytes
        };
        let pairs: [(i64, u64); 4] = [
            (9_007_199_254_740_993, 9_007_199_254_740_993),
            (-9_007_199_254_740_993, u64::MAX),
            (i64::MAX, 9_223_372_036_854_775_807),
            (i64::MIN, 0),
        ];

        let mut wrong = Vec::new();
        for (stamp, big_endian) in [(None, false), (Some("le"), false), (Some("be"), true)] {
            for (i, u) in pairs {
                let mut block = ordered(i.to_le_bytes(), big_endian);
                block.extend(ordered(u.to_le_bytes(), big_endian));
                let decoded = dicts(stamp).decode_payload("Wide", "Params", &block);
                let want = serde_json::json!({ "i": i.to_string(), "u": u.to_string() });
                if decoded.as_ref() != Some(&want) {
                    wrong.push(format!("{stamp:?} {i} {u}: {decoded:?}"));
                }
                let text = serde_json::to_string(&decoded).unwrap();
                if !text.contains(&format!(r#""i":"{i}""#))
                    || !text.contains(&format!(r#""u":"{u}""#))
                {
                    wrong.push(format!("{stamp:?} read text {text}"));
                }
            }

            let mut table = ordered(2u64.to_le_bytes(), big_endian);
            for (v, w) in [(i64::MIN, 7u32), (9_007_199_254_740_993, 8)] {
                table.extend(ordered(v.to_le_bytes(), big_endian));
                let mut w = w.to_le_bytes().to_vec();
                if big_endian {
                    w.reverse();
                }
                table.extend(w);
            }
            let decoded =
                dicts(stamp).decode_variable_length_for("TUNABLE_PARAM", &table, Some("Table"));
            let want = serde_json::json!({
                "header": { "n": "2" },
                "entries": [
                    { "v": "-9223372036854775808", "w": 7 },
                    { "v": "9007199254740993", "w": 8 },
                ],
            });
            if decoded.as_ref().map(|d| &d.3) != Some(&want) {
                wrong.push(format!("{stamp:?} header and entries: {decoded:?}"));
            }
        }
        assert!(wrong.is_empty(), "read otherwise: {wrong:#?}");
    }

    /// @test A record table refuses each malformed definition by name,
    /// so a broken table fails at load instead of decoding values under
    /// the wrong channel: an id width other than 2 or 4, an id field
    /// past the header, no records, a record id declared twice, a
    /// record with no channel name or zero size, and a record APID that
    /// is not a number. The well-formed table loads.
    #[test]
    fn record_table_refuses_each_malformed_definition() {
        let table = |id_size: usize, id_offset: usize, apid: &str, records: &str| {
            serde_json::from_str::<RecordTable>(&format!(
                r#"{{"record_apid": "{apid}", "id_offset": {id_offset}, "id_size": {id_size},
                     "header_size": 6, "records": [{records}]}}"#
            ))
            .unwrap()
        };
        let record = |channel: &str, size: usize| {
            format!(r#"{{"id": 1, "channel": "{channel}", "type": "uint", "size": {size}}}"#)
        };
        let one = record("a.b", 4);
        assert!(table(4, 2, "0x001", &one).validate().is_ok());
        for (bad, why) in [
            (table(3, 2, "0x001", &one), "id_size 3 is not 2 or 4"),
            (
                table(4, 3, "0x001", &one),
                "id field (3+4) does not fit in the 6-byte header",
            ),
            (table(4, 2, "0x001", ""), "no records declared"),
            (
                table(4, 2, "0x001", &format!("{one}, {one}")),
                "record id 1 declared twice",
            ),
            (
                table(4, 2, "0x001", &record(" ", 4)),
                "record id 1 has no channel name",
            ),
            (
                table(4, 2, "0x001", &record("a.b", 0)),
                "channel 'a.b' has zero size",
            ),
            (
                table(4, 2, "tlm", &one),
                "record_apid 'tlm' is not a number",
            ),
        ] {
            let e = bad.validate().unwrap_err();
            assert!(e.contains(why), "{e}");
        }
    }

    /// @test A byte_order stamp is evidence, so only the two
    /// generator spellings load: a record table or struct dictionary
    /// with any other value is refused by name instead of decoding
    /// little-endian by default, and a skip_apids entry that is not a
    /// number is refused too.
    #[test]
    fn byte_order_and_skip_apids_are_validated() {
        assert!(check_byte_order(None).is_ok());
        assert!(check_byte_order(Some("le")).is_ok());
        assert!(check_byte_order(Some("be")).is_ok());
        for bad in ["BE", "big", "big-endian", ""] {
            let e = check_byte_order(Some(bad)).unwrap_err();
            assert!(e.contains(&format!("'{bad}'")), "{e}");
        }
        let table = |byte_order: &str, skip: &str| {
            serde_json::from_str::<RecordTable>(&format!(
                r#"{{"record_apid": "0x001", "id_offset": 2, "id_size": 4,
                     "header_size": 17, "byte_order": "{byte_order}",
                     "skip_apids": ["{skip}"],
                     "records": [{{"id": 1, "channel": "a.b", "type": "uint", "size": 4}}]}}"#
            ))
            .unwrap()
        };
        assert!(table("be", "0x002").validate().is_ok());
        assert!(table("big", "0x002")
            .validate()
            .unwrap_err()
            .contains("byte_order 'big'"));
        assert!(table("be", "events")
            .validate()
            .unwrap_err()
            .contains("skip_apids entry 'events'"));
    }

    /// @test An undecoded record's layout is walked by its segments:
    /// fixed bytes and big-endian length prefixes, in order, with
    /// None when the data ends first; the table refuses a skip that
    /// reuses a record id, an empty layout, or an odd prefix width.
    #[test]
    fn skip_layouts_measure_and_validate() {
        use LayoutStep::{Fixed, Prefixed};
        // enum U32 + string(len 3) + status U8
        let layout = [
            Fixed { fixed: 4 },
            Prefixed { prefixed: 2 },
            Fixed { fixed: 1 },
        ];
        let data = [0, 0, 0, 1, 0, 3, b'a', b'b', b'c', 9, 0xFF];
        assert_eq!(skip_len(&layout, &data), Some(10));
        assert_eq!(skip_len(&layout, &data[..9]), None, "status byte missing");
        assert_eq!(skip_len(&layout, &data[..5]), None, "prefix cut short");
        assert_eq!(
            skip_len(&[Prefixed { prefixed: 4 }], &[0, 0, 0, 0]),
            Some(4)
        );

        let table = |skip: &str| {
            serde_json::from_str::<RecordTable>(&format!(
                r#"{{"record_apid": "0x001", "id_offset": 2, "id_size": 4,
                     "header_size": 17,
                     "records": [{{"id": 1, "channel": "a.b", "type": "uint", "size": 4}}],
                     "skip": [{skip}]}}"#
            ))
            .unwrap()
        };
        assert!(
            table(r#"{"id": 2, "channel": "a.s", "layout": [{"prefixed": 2}]}"#)
                .validate()
                .is_ok()
        );
        for (bad, why) in [
            (
                r#"{"id": 1, "channel": "a.s", "layout": [{"fixed": 4}]}"#,
                "skip id 1",
            ),
            (
                r#"{"id": 2, "channel": "a.s", "layout": []}"#,
                "empty layout",
            ),
            (
                r#"{"id": 2, "channel": "a.s", "layout": [{"prefixed": 3}]}"#,
                "3-byte length prefix",
            ),
            (
                r#"{"id": 2, "channel": "a.s", "layout": [{"fixed": 0}]}"#,
                "zero-length",
            ),
        ] {
            let e = table(bad).validate().unwrap_err();
            assert!(e.contains(why), "{e}");
        }
    }
}
