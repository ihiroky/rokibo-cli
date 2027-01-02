//! Macros of the `cormoran__runtime_macro` subsystem.

use std::collections::BTreeMap;
use std::fmt::Write;

use prost::Message;
use serde_json::{Value as Json, json};

use crate::behavior::{Assignment, Catalog};
use crate::error::{Error, Kind, Result, device_error};
use crate::keys;
use crate::proto::runtime_behaviors::Binding;
use crate::proto::runtime_macro as pb;
use crate::session::{Port, Session, frame, unexpected};
use pb::macro_step::Step;
use pb::request::RequestType;
use pb::response::ResponseType;

pub const SUBSYSTEM: &str = "cormoran__runtime_macro";
const MAX_NAME_BYTES: usize = 24;
/// Key taps and other steps that the firmware plays at most.
const MAX_ACTIONS: usize = 64;
// The firmware drops what does not fit its receive buffer of 192 bytes. Leaves room for the
// messages around the request.
const MAX_REQUEST_BYTES: usize = 164;
const MAX_TAP_MS: u32 = 10_000;
/// What the firmware stores in the shared memory besides the name and the steps.
const OVERHEAD_BYTES: usize = 7;
const STEPS: [&str; 6] = ["tap:", "press:", "release:", "delay:", "text:", "keys:"];

const LSHFT: u32 = 0x0200_0000;
const KEYBOARD: u32 = 0x07_0000;
const PACKED_SHIFT: u8 = 0x80;
const FIRST_PACKED: u8 = 0x04;
/// What the keys from `FIRST_PACKED` type on a US layout, without and with Shift.
/// A line feed stands for a key that `text` leaves to `keys`.
const TYPED: [&[u8]; 2] = [
    b"abcdefghijklmnopqrstuvwxyz1234567890\n\n\n\n -=[]\\\n;'`,./",
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZ!@#$%^&*()\n\n\n\n\n_+{}|\n:\"~<>?",
];

type Parsed<T> = std::result::Result<T, String>;

#[derive(Clone, Copy)]
enum Action {
    Tap,
    Press,
    Release,
}

/// A step whose behavior, if any, is still to be looked up.
enum Draft {
    Behavior(Action, String),
    Ready(Step),
}

/// What `add` and `set` are to store.
pub struct Macro {
    name: Option<String>,
    steps: Vec<Draft>,
}

pub enum Change<'a> {
    Add(&'a Macro),
    Set(&'a Macro),
    Delete,
}

/// Finds mistakes that do not depend on the keyboard.
pub fn parse(args: &[String], adding: bool) -> Result<Macro> {
    let mut wanted = Macro {
        name: None,
        steps: Vec::new(),
    };
    for arg in args {
        // `step=` may be left out, but only before the name of a step. Otherwise a mistyped
        // setting would be reported as a wrong step.
        let (key, value) = if STEPS.iter().any(|step| arg.starts_with(step)) {
            ("step", arg.as_str())
        } else {
            arg.split_once('=').ok_or_else(|| {
                Error::usage(format!(
                    "{arg} を読み取れません。name=<名前> か、次のどれかで始まる手順を指定してください: {}",
                    STEPS.join(" ")
                ))
            })?
        };
        match key {
            "name" if wanted.name.is_some() => {
                return Err(Error::usage("name を2回指定しています。"));
            }
            "name" => wanted.name = Some(parse_name(value).map_err(|it| at(key, &it))?),
            "step" => wanted
                .steps
                .push(parse_step(value).map_err(|it| at(value, &it))?),
            _ => {
                return Err(Error::usage(format!(
                    "設定 {key} はありません。使える設定: name、step"
                )));
            }
        }
    }
    if adding && wanted.name.is_none() {
        return Err(Error::usage("name を指定してください。"));
    }
    if adding && wanted.steps.is_empty() {
        return Err(Error::usage("手順を指定してください。"));
    }
    let actions: usize = wanted
        .steps
        .iter()
        .map(|step| match step {
            Draft::Ready(Step::KeyTapSequence(keys)) => keys.packed_keys.len(),
            _ => 1,
        })
        .sum();
    if actions > MAX_ACTIONS {
        return Err(Error::usage(format!(
            "手順が多すぎます（{actions}個）。text と keys の1文字をそれぞれ1個と数えて、{MAX_ACTIONS}個までです。"
        )));
    }
    Ok(wanted)
}

fn at(key: &str, reason: &str) -> Error {
    Error::usage(format!("{key}: {reason}"))
}

fn parse_name(name: &str) -> Parsed<String> {
    if name.is_empty() || name.len() > MAX_NAME_BYTES {
        return Err(format!(
            "名前は UTF-8 で1〜{MAX_NAME_BYTES}バイトです（日本語は1文字3バイト）。"
        ));
    }
    if name.chars().any(char::is_control) {
        return Err("名前に改行などの制御文字は使えません。".to_owned());
    }
    Ok(name.to_owned())
}

fn parse_step(text: &str) -> Parsed<Draft> {
    let (kind, value) = text
        .split_once(':')
        .filter(|(kind, _)| {
            STEPS
                .iter()
                .any(|step| step.strip_suffix(':') == Some(kind))
        })
        .ok_or_else(|| format!("手順は次のどれかで始めてください: {}", STEPS.join(" ")))?;
    let behavior = |action| Ok(Draft::Behavior(action, value.to_owned()));
    let sequence = |packed_keys: Vec<u8>| {
        Draft::Ready(Step::KeyTapSequence(pb::KeyTapSequenceStep { packed_keys }))
    };
    match kind {
        "tap" => behavior(Action::Tap),
        "press" => behavior(Action::Press),
        "release" => behavior(Action::Release),
        "delay" => value
            .parse()
            .map(|delay_ms| Draft::Ready(Step::Delay(pb::DelayStep { delay_ms })))
            .map_err(|_| "待つ時間はミリ秒の整数で指定してください。".to_owned()),
        "text" if value.is_empty() => Err("文字を指定してください。".to_owned()),
        "text" => value
            .chars()
            .map(pack_char)
            .collect::<Parsed<_>>()
            .map(sequence),
        _ => value
            .split(',')
            .map(|key| pack_key(key.trim()))
            .collect::<Parsed<_>>()
            .map(sequence),
    }
}

fn pack_char(char: char) -> Parsed<u8> {
    for (keys, shift) in TYPED.iter().zip([0, PACKED_SHIFT]) {
        let index = (char != '\n')
            .then(|| keys.iter().position(|key| char::from(*key) == char))
            .flatten();
        if let Some(index) = index {
            return Ok((FIRST_PACKED + index as u8) | shift);
        }
    }
    Err(format!(
        "{char:?} は入力できません。text で使えるのは、英数字と US 配列の記号、空白です。"
    ))
}

fn pack_key(text: &str) -> Parsed<u8> {
    let key = keys::parse(text)?;
    let last = FIRST_PACKED as usize + TYPED[0].len() - 1;
    let usage = (key & !LSHFT).checked_sub(KEYBOARD);
    match usage {
        Some(usage) if (FIRST_PACKED as usize..=last).contains(&(usage as usize)) => {
            Ok(usage as u8 | if key & LSHFT != 0 { PACKED_SHIFT } else { 0 })
        }
        _ => Err(format!(
            "{text} は keys では使えません。tap:key:{text} のように指定してください。"
        )),
    }
}

fn typed(packed: u8) -> Option<char> {
    let index = (packed & !PACKED_SHIFT).checked_sub(FIRST_PACKED)?;
    TYPED[usize::from(packed >= PACKED_SHIFT)]
        .get(usize::from(index))
        .filter(|key| **key != b'\n')
        .map(|key| char::from(*key))
}

fn request<P: Port>(session: &mut Session<P>, request_type: RequestType) -> Result<ResponseType> {
    let request = pb::Request {
        request_type: Some(request_type),
    };
    let response: pb::Response = session.call(SUBSYSTEM, &request)?;
    match response.response_type {
        Some(ResponseType::Error(error)) => Err(device_error(error.code, &error.message)),
        Some(response) => Ok(response),
        None => Err(unexpected()),
    }
}

fn detail<P: Port>(session: &mut Session<P>, request_type: RequestType) -> Result<pb::MacroDetail> {
    match request(session, request_type)? {
        ResponseType::GetMacro(response) => response.r#macro.ok_or_else(unexpected),
        _ => Err(unexpected()),
    }
}

fn settings<P: Port>(
    session: &mut Session<P>,
    request_type: RequestType,
) -> Result<pb::MacroGlobalSettings> {
    match request(session, request_type)? {
        ResponseType::GetMacroGlobalSettings(response) => response.settings.ok_or_else(unexpected),
        _ => Err(unexpected()),
    }
}

pub fn discard<P: Port>(session: &mut Session<P>) -> Result<()> {
    request(
        session,
        RequestType::DiscardMacros(pb::DiscardMacrosRequest {}),
    )?;
    eprintln!("保存していない変更を破棄しました。");
    Ok(())
}

/// Works while the keyboard is locked, and with older firmware.
pub fn defaults<P: Port>(session: &mut Session<P>) -> Result<pb::MacroGlobalSettings> {
    settings(
        session,
        RequestType::GetMacroGlobalSettings(pb::GetMacroGlobalSettingsRequest {}),
    )
}

pub fn require_api(settings: &pb::MacroGlobalSettings) -> Result<()> {
    if settings.api_version == 0 {
        return Err(Error::failed(
            "このファームウェアでは、CLI からマクロを扱えません。ファームウェアを更新してください。",
        ));
    }
    Ok(())
}

/// Names and sizes. Works while the keyboard is locked, and with older firmware.
pub fn list<P: Port>(session: &mut Session<P>) -> Result<pb::ListMacrosResponse> {
    match request(session, RequestType::ListMacros(pb::ListMacrosRequest {}))? {
        ResponseType::ListMacros(mut list) => {
            list.macros.sort_by_key(|it| it.slot);
            Ok(list)
        }
        _ => Err(unexpected()),
    }
}

/// Also returns an unused slot, which has no name.
fn read<P: Port>(session: &mut Session<P>, slot: u32) -> Result<pb::MacroDetail> {
    detail(session, RequestType::GetMacro(pb::GetMacroRequest { slot }))
}

/// Also returns an unused slot, but not one that does not exist.
pub fn find<P: Port>(session: &mut Session<P>, slot: u32) -> Result<pb::MacroDetail> {
    let settings = defaults(session)?;
    require_api(&settings)?;
    if slot >= settings.max_entries {
        return Err(Error::usage(format!(
            "マクロの番号は 0〜{} で指定してください。",
            settings.max_entries.saturating_sub(1)
        )));
    }
    read(session, slot)
}

fn missing(slot: u32) -> Error {
    Error::failed(format!(
        "マクロ {slot} は登録されていません。作成するには macro add を使ってください。"
    ))
}

pub fn get<P: Port>(session: &mut Session<P>, slot: u32) -> Result<pb::MacroDetail> {
    let found = find(session, slot)?;
    if found.name.is_empty() {
        return Err(missing(slot));
    }
    Ok(found)
}

/// The requests that store a macro.
pub struct Plan {
    apply: pb::ApplyMacroRequest,
    /// Replaces the steps, if any.
    steps: Vec<pb::MacroStep>,
}

/// Changes and stores one macro, or nothing.
pub fn change<P: Port>(
    session: &mut Session<P>,
    catalog: &Catalog,
    slot: u32,
    change: &Change,
    discard_unsaved: bool,
) -> Result<pb::MacroDetail> {
    let mut before = find(session, slot)?;
    // Report mistakes before discarding anything.
    let mut plan = self::plan(catalog, &before, change)?;
    if before.unsaved && discard_unsaved {
        discard(session)?;
        before = read(session, slot)?;
        plan = self::plan(catalog, &before, change)?;
    }
    if !before.unsaved {
        check_room(session, &before, &plan)?;
    }
    store(session, &before, &plan)
}

/// Stores what `plan` returned for `before`, or nothing.
pub fn store<P: Port>(
    session: &mut Session<P>,
    before: &pb::MacroDetail,
    plan: &Plan,
) -> Result<pb::MacroDetail> {
    stage(session, &plan.steps).map_err(|error| match error.kind {
        Kind::Timeout => Error::failed(format!("{error} 設定は変わっていません。")),
        _ => error,
    })?;
    let error = match detail(session, RequestType::ApplyMacro(plan.apply.clone())) {
        Err(error) if error.kind == Kind::Timeout => error,
        result => return result,
    };
    // The device may have stored the macro and only the response got lost.
    let unknown = || unknown(&error, "macro list");
    let actual = read(session, before.slot).map_err(|_| unknown())?;
    if !actual.unsaved && is_stored(plan, &actual) {
        Ok(actual)
    } else if actual.revision == before.revision {
        Err(Error::failed(format!("{error} 設定は変わっていません。")))
    } else {
        Err(unknown())
    }
}

fn unknown(error: &Error, command: &str) -> Error {
    Error::new(
        Kind::Unknown,
        format!("{error} 設定が変わったか確認できませんでした。{command} で確認してください。"),
    )
}

pub fn plan(catalog: &Catalog, before: &pb::MacroDetail, change: &Change) -> Result<Plan> {
    let slot = before.slot;
    let unused = before.name.is_empty();
    let mut apply = pb::ApplyMacroRequest {
        slot,
        expected_revision: Some(before.revision),
        ..Default::default()
    };
    let wanted = match change {
        Change::Set(_) | Change::Delete if unused => return Err(missing(slot)),
        Change::Add(_) if !unused => {
            return Err(Error::failed(format!(
                "マクロ {slot} は登録済みです。変更するには macro set を使ってください。"
            )));
        }
        Change::Delete => {
            apply.remove = true;
            return Ok(Plan {
                apply,
                steps: Vec::new(),
            });
        }
        Change::Add(wanted) | Change::Set(wanted) => wanted,
    };
    let steps = wanted
        .steps
        .iter()
        .map(|draft| {
            let step = match draft {
                Draft::Ready(step) => step.clone(),
                Draft::Behavior(action, text) => {
                    let binding = catalog
                        .parse_any_binding(text)
                        .map_err(|reason| at(text, &reason))?;
                    let binding = pb::BehaviorBinding {
                        behavior_id: binding.behavior_id,
                        param1: binding.param1,
                        param2: binding.param2,
                    };
                    match action {
                        Action::Tap => Step::Tap(binding),
                        Action::Press => Step::Down(binding),
                        Action::Release => Step::Up(binding),
                    }
                }
            };
            Ok(pb::MacroStep { step: Some(step) })
        })
        .collect::<Result<Vec<_>>>()?;
    apply.name = wanted.name.clone();
    apply.staged_step_count = (!steps.is_empty()).then_some(steps.len() as u32);
    Ok(Plan { apply, steps })
}

/// The size of the steps as the firmware stores them.
fn stored_size(steps: &[pb::MacroStep]) -> usize {
    let varint = prost::length_delimiter_len;
    let binding = |it: &pb::BehaviorBinding| {
        varint(it.behavior_id as usize) + varint(it.param1 as usize) + varint(it.param2 as usize)
    };
    let sizes = steps.iter().filter_map(|step| step.step.as_ref());
    1 + sizes
        .map(|step| {
            1 + match step {
                Step::Tap(it) | Step::Down(it) | Step::Up(it) => binding(it),
                Step::Delay(it) => varint(it.delay_ms as usize),
                Step::KeyTapSequence(it) => {
                    prost::length_delimiter_len(it.packed_keys.len()) + it.packed_keys.len()
                }
            }
        })
        .sum::<usize>()
}

impl Plan {
    /// The macro after `store`.
    pub fn planned(&self, before: &pb::MacroDetail) -> pb::MacroDetail {
        let mut after = before.clone();
        if self.apply.remove {
            after.name.clear();
            after.steps.clear();
            after.encoded_size = 0;
        }
        if let Some(name) = &self.apply.name {
            after.name = name.clone();
        }
        if self.apply.staged_step_count.is_some() {
            after.steps = self.steps.clone();
            after.encoded_size = stored_size(&self.steps) as u32;
        }
        after
    }
}

/// A macro before and after a change.
pub struct Planned {
    pub before: pb::MacroDetail,
    pub plan: Plan,
}

/// The memory that a macro takes.
fn room(detail: &pb::MacroDetail) -> i64 {
    match detail.name.len() {
        0 => 0,
        length => (length + detail.encoded_size as usize + OVERHEAD_BYTES) as i64,
    }
}

/// Finds an order in which the keyboard accepts each of the changes, as it checks the names and
/// the memory every time. Names the slot to blame if there is none.
pub fn order(
    settings: &pb::MacroGlobalSettings,
    list: &pb::ListMacrosResponse,
    mut changes: Vec<Planned>,
) -> std::result::Result<Vec<Planned>, (u32, String)> {
    let mut names: BTreeMap<u32, String> = list
        .macros
        .iter()
        .map(|it| (it.slot, it.name.clone()))
        .collect();
    let mut wanted = names.clone();
    let total = i64::from(settings.pool_bytes_total);
    let mut used = i64::from(settings.pool_bytes_used);
    let mut needed = used;
    let grows = |it: &Planned| room(&it.plan.planned(&it.before)) - room(&it.before);
    for change in &changes {
        let slot = change.before.slot;
        let after = change.plan.planned(&change.before);
        if after.encoded_size > list.max_macro_bytes {
            return Err((
                slot,
                format!(
                    "手順が長すぎます（{}バイト）。1件のマクロは{}バイトまでです。",
                    after.encoded_size, list.max_macro_bytes
                ),
            ));
        }
        needed += grows(change);
        wanted.insert(slot, after.name);
    }
    for change in &changes {
        let slot = change.before.slot;
        let name = &wanted[&slot];
        let other = wanted
            .iter()
            .find(|(other, it)| **other != slot && !name.is_empty() && *it == name);
        if let Some((other, _)) = other {
            return Err((
                slot,
                format!("{name} という名前はマクロ {other} と重複しています。"),
            ));
        }
    }
    changes.sort_by_key(grows);
    if let Some(last) = changes.last().filter(|_| needed > total) {
        return Err((
            last.before.slot,
            format!("マクロ全体の容量が足りません（必要 {needed}バイト、上限 {total}バイト）。"),
        ));
    }

    let mut ordered = Vec::new();
    while !changes.is_empty() {
        let next = changes.iter().position(|it| {
            let slot = it.before.slot;
            let taken = names
                .iter()
                .any(|(other, name)| *other != slot && *name == wanted[&slot]);
            (wanted[&slot].is_empty() || !taken) && used + grows(it) <= total.max(used)
        });
        let Some(next) = next else {
            return Err((
                changes[0].before.slot,
                "マクロの名前を入れ替える変更は、1回では保存できません。別の名前に変えてから、もう一度変えてください。"
                    .to_owned(),
            ));
        };
        let change = changes.remove(next);
        let slot = change.before.slot;
        used += grows(&change);
        names.insert(slot, wanted[&slot].clone());
        ordered.push(change);
    }
    Ok(ordered)
}

/// Explains the refusals that the keyboard reports without a reason.
fn check_room<P: Port>(
    session: &mut Session<P>,
    before: &pb::MacroDetail,
    plan: &Plan,
) -> Result<()> {
    if plan.apply.remove {
        return Ok(());
    }
    let list = list(session)?;
    let name = plan.apply.name.as_ref().unwrap_or(&before.name);
    if let Some(other) = list
        .macros
        .iter()
        .find(|it| it.slot != before.slot && it.name == *name)
    {
        return Err(Error::usage(format!(
            "{name} という名前はマクロ {} が使っています。",
            other.slot
        )));
    }
    let size = match plan.apply.staged_step_count {
        Some(_) => stored_size(&plan.steps),
        None => before.encoded_size as usize,
    };
    let max = list.max_macro_bytes as usize;
    if size > max {
        return Err(Error::usage(format!(
            "手順が長すぎます（{size}バイト）。1件のマクロは{max}バイトまでです。"
        )));
    }
    let settings = defaults(session)?;
    let old = match before.name.len() {
        0 => 0,
        length => length + before.encoded_size as usize + OVERHEAD_BYTES,
    };
    let others = (settings.pool_bytes_used as usize).saturating_sub(old);
    let free = (settings.pool_bytes_total as usize).saturating_sub(others);
    let needed = name.len() + size + OVERHEAD_BYTES;
    if needed > free {
        return Err(Error::usage(format!(
            "マクロ全体の容量が足りません（必要 {needed}バイト、空き {free}バイト）。ほかのマクロを減らしてください。"
        )));
    }
    Ok(())
}

fn stage<P: Port>(session: &mut Session<P>, steps: &[pb::MacroStep]) -> Result<()> {
    let mut sent = 0;
    while sent < steps.len() {
        let mut part = pb::StageMacroStepsRequest {
            offset: sent as u32,
            steps: Vec::new(),
        };
        for step in &steps[sent..] {
            part.steps.push(step.clone());
            let request = pb::Request {
                request_type: Some(RequestType::StageMacroSteps(part.clone())),
            };
            // A single step always fits.
            if part.steps.len() > 1 && frame(&request.encode_to_vec()).len() > MAX_REQUEST_BYTES {
                part.steps.pop();
                break;
            }
        }
        sent += part.steps.len();
        match request(session, RequestType::StageMacroSteps(part))? {
            ResponseType::Status(status) if status.affected_count == sent as u32 => {}
            _ => return Err(unexpected()),
        }
    }
    Ok(())
}

fn is_stored(plan: &Plan, actual: &pb::MacroDetail) -> bool {
    if plan.apply.remove {
        return actual.name.is_empty();
    }
    plan.apply
        .name
        .as_ref()
        .is_none_or(|name| *name == actual.name)
        && (plan.steps.is_empty() || plan.steps == actual.steps)
}

pub fn parse_defaults(assignments: &[Assignment]) -> Result<u32> {
    let [Assignment { key, value }] = assignments else {
        return Err(Error::usage("tap_ms を2回指定しています。"));
    };
    if key != "tap_ms" {
        return Err(Error::usage(format!(
            "設定 {key} はありません。使える設定: tap_ms"
        )));
    }
    value
        .parse()
        .ok()
        .filter(|ms| *ms <= MAX_TAP_MS)
        .ok_or_else(|| {
            at(
                key,
                &format!("0〜{MAX_TAP_MS} の整数（ミリ秒）で指定してください。"),
            )
        })
}

pub fn set_defaults<P: Port>(
    session: &mut Session<P>,
    tap_ms: u32,
    discard_unsaved: bool,
) -> Result<pb::MacroGlobalSettings> {
    let mut before = defaults(session)?;
    require_api(&before)?;
    if before.unsaved && discard_unsaved {
        discard(session)?;
        before = defaults(session)?;
    }
    store_defaults(session, &before, tap_ms)
}

/// Stores the value if the settings are still `before`.
pub fn store_defaults<P: Port>(
    session: &mut Session<P>,
    before: &pb::MacroGlobalSettings,
    tap_ms: u32,
) -> Result<pb::MacroGlobalSettings> {
    let apply = pb::ApplyMacroGlobalSettingsRequest {
        expected_revision: Some(before.revision),
        tap_ms: Some(tap_ms),
    };
    let error = match settings(session, RequestType::ApplyMacroGlobalSettings(apply)) {
        Err(error) if error.kind == Kind::Timeout => error,
        result => return result,
    };
    let unknown = || unknown(&error, "macro defaults get");
    let actual = defaults(session).map_err(|_| unknown())?;
    if actual.tap_ms == tap_ms && !actual.unsaved {
        Ok(actual)
    } else if actual.revision == before.revision {
        Err(Error::failed(format!("{error} 設定は変わっていません。")))
    } else {
        Err(unknown())
    }
}

pub fn defaults_text(settings: &pb::MacroGlobalSettings) -> String {
    format!("tap_ms={}\n", settings.tap_ms)
}

fn format_step(step: &Step, catalog: &Catalog) -> String {
    let binding = |it: &pb::BehaviorBinding| {
        catalog.format_binding(&Binding {
            behavior_id: it.behavior_id,
            param1: it.param1,
            param2: it.param2,
        })
    };
    match step {
        Step::Tap(it) => format!("tap:{}", binding(it)),
        Step::Down(it) => format!("press:{}", binding(it)),
        Step::Up(it) => format!("release:{}", binding(it)),
        Step::Delay(it) => format!("delay:{}", it.delay_ms),
        Step::KeyTapSequence(it) => {
            if let Some(text) = it.packed_keys.iter().map(|key| typed(*key)).collect() {
                let text: String = text;
                return format!("text:{text}");
            }
            let names: Vec<_> = it
                .packed_keys
                .iter()
                .map(|key| {
                    let shift = if *key & PACKED_SHIFT != 0 { LSHFT } else { 0 };
                    keys::format(shift | KEYBOARD | u32::from(key & !PACKED_SHIFT))
                })
                .collect();
            format!("keys:{}", names.join(","))
        }
    }
}

fn format_steps(detail: &pb::MacroDetail, catalog: &Catalog) -> Vec<String> {
    detail
        .steps
        .iter()
        .filter_map(|step| step.step.as_ref())
        // Other clients may store an empty sequence, which does nothing.
        .filter(|step| !matches!(step, Step::KeyTapSequence(it) if it.packed_keys.is_empty()))
        .map(|step| format_step(step, catalog))
        .collect()
}

/// Lines that can be used as arguments of `set` and `add`.
pub fn to_text(detail: &pb::MacroDetail, catalog: &Catalog) -> String {
    let mut text = format!("name={}\n", detail.name);
    for step in format_steps(detail, catalog) {
        let _ = writeln!(text, "step={step}");
    }
    text
}

pub fn to_json(detail: &pb::MacroDetail, catalog: &Catalog) -> Json {
    let settings = (!detail.name.is_empty()).then(|| {
        json!({
            "name": detail.name,
            "steps": format_steps(detail, catalog),
        })
    });
    json!({
        "slot": detail.slot,
        "unsaved": detail.unsaved,
        "settings": settings,
    })
}

pub fn list_text(list: &pb::ListMacrosResponse) -> String {
    let mut text = String::new();
    for it in &list.macros {
        let unsaved = if it.has_unsaved_changes {
            "、未保存"
        } else {
            ""
        };
        let _ = writeln!(
            text,
            "{:>2}  {}（{}バイト{unsaved}）",
            it.slot, it.name, it.encoded_size
        );
    }
    text
}

pub fn list_json(list: &pb::ListMacrosResponse) -> Json {
    let macros = list.macros.iter().map(|it| {
        json!({
            "slot": it.slot,
            "name": it.name,
            "bytes": it.encoded_size,
            "unsaved": it.has_unsaved_changes,
        })
    });
    macros.collect()
}
