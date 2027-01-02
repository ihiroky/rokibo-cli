//! Combos of the `cormoran__runtime_combo` subsystem.

use std::fmt::Write;

use serde_json::{Value as Json, json};

use crate::behavior::{Assignment, Catalog, parse_bool};
use crate::error::{Error, Kind, Result, device_error};
use crate::proto::runtime_behaviors::Binding;
use crate::proto::runtime_combo as pb;
use crate::session::{Port, Session, unexpected};
use pb::request::RequestType;
use pb::response::ResponseType;
use pb::{ComboSource, SlowReleaseOverride};

pub const SUBSYSTEM: &str = "cormoran__runtime_combo";
const MAX_NAME_BYTES: usize = 63;
const MAX_POSITIONS: usize = 16;
const LAYERS: u32 = 32;
const SETTINGS: [&str; 8] = [
    "name",
    "positions",
    "binding",
    "layers",
    "enabled",
    "timeout_ms",
    "require_prior_idle_ms",
    "slow_release",
];
const DEFAULTS: [&str; 3] = ["timeout_ms", "slow_release", "require_prior_idle_ms"];

type Parsed<T> = std::result::Result<T, String>;

pub enum Change<'a> {
    Add(&'a [Assignment]),
    Set(&'a [Assignment]),
    Delete,
}

/// Finds mistakes that do not depend on the keyboard.
pub fn check(assignments: &[Assignment], adding: bool) -> Result<()> {
    check_names(assignments, &SETTINGS)?;
    let mut apply = pb::ApplyComboRequest::default();
    for Assignment { key, value } in assignments {
        // The names of behaviors are only known to the keyboard.
        if key != "binding" {
            assign(&mut apply, key, value).map_err(|reason| at(key, &reason))?;
        }
    }
    if adding {
        for required in ["positions", "binding"] {
            if !assignments.iter().any(|it| it.key == required) {
                return Err(Error::usage(format!("{required} を指定してください。")));
            }
        }
    }
    Ok(())
}

pub fn check_defaults(assignments: &[Assignment]) -> Result<()> {
    check_names(assignments, &DEFAULTS)?;
    plan_defaults(assignments).map(drop)
}

fn check_names(assignments: &[Assignment], names: &[&str]) -> Result<()> {
    for (index, Assignment { key, .. }) in assignments.iter().enumerate() {
        if !names.contains(&key.as_str()) {
            return Err(Error::usage(format!(
                "設定 {key} はありません。使える設定: {}",
                names.join("、")
            )));
        }
        if assignments[..index].iter().any(|other| other.key == *key) {
            return Err(Error::usage(format!("{key} を2回指定しています。")));
        }
    }
    Ok(())
}

fn at(key: &str, reason: &str) -> Error {
    Error::usage(format!("{key}: {reason}"))
}

fn assign(apply: &mut pb::ApplyComboRequest, key: &str, value: &str) -> Parsed<()> {
    match key {
        "name" => {
            if value.len() > MAX_NAME_BYTES {
                return Err(format!(
                    "名前は UTF-8 で {MAX_NAME_BYTES} バイトまでです（日本語は1文字3バイト）。"
                ));
            }
            if value.chars().any(char::is_control) {
                return Err("名前に改行などの制御文字は使えません。".to_owned());
            }
            apply.name = Some(value.to_owned());
        }
        "positions" => apply.key_positions = parse_positions(value)?,
        "layers" => apply.layer_mask = Some(parse_layers(value)?),
        "enabled" => apply.enabled = Some(parse_bool(value)?),
        "timeout_ms" => apply.timeout_ms = Some(parse_ms(value, 0)?),
        "require_prior_idle_ms" => apply.require_prior_idle_ms = Some(parse_ms(value, 0)?),
        "slow_release" => {
            let value = match value {
                "default" => SlowReleaseOverride::Inherit,
                "true" => SlowReleaseOverride::On,
                "false" => SlowReleaseOverride::Off,
                _ => return Err("true、false、default のどれかを指定してください。".to_owned()),
            };
            apply.slow_release_override = Some(value.into());
        }
        _ => unreachable!("{key} is not a setting of a combo"),
    }
    Ok(())
}

fn parse_numbers(text: &str) -> Option<Vec<u32>> {
    let mut numbers = text
        .split(',')
        .map(|number| number.trim().parse().ok())
        .collect::<Option<Vec<u32>>>()?;
    numbers.sort_unstable();
    let given = numbers.len();
    numbers.dedup();
    (numbers.len() == given).then_some(numbers)
}

fn parse_positions(text: &str) -> Parsed<Vec<u32>> {
    parse_numbers(text)
        .filter(|it| (2..=MAX_POSITIONS).contains(&it.len()) && it.iter().all(|p| *p < 0x1_0000))
        .ok_or_else(|| {
            format!(
                "キーの位置の番号を、0,1 のように重複なく2〜{MAX_POSITIONS}個指定してください。"
            )
        })
}

fn parse_layers(text: &str) -> Parsed<u32> {
    if text == "all" {
        return Ok(0);
    }
    parse_numbers(text)
        .filter(|layers| layers.iter().all(|layer| *layer < LAYERS))
        .map(|layers| layers.iter().fold(0, |mask, layer| mask | 1 << layer))
        .ok_or_else(|| {
            format!(
                "0〜{} のレイヤー番号を、1,2 のように重複なく指定してください。すべてのレイヤーなら all を指定します。",
                LAYERS - 1
            )
        })
}

fn parse_ms(text: &str, min: u32) -> Parsed<u32> {
    let max = u16::MAX.into();
    text.parse()
        .ok()
        .filter(|ms| (min..=max).contains(ms))
        .ok_or_else(|| format!("{min}〜{max} の整数（ミリ秒）で指定してください。"))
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

fn combo<P: Port>(session: &mut Session<P>, request_type: RequestType) -> Result<pb::Combo> {
    match request(session, request_type)? {
        ResponseType::GetCombo(response) => response.combo.ok_or_else(unexpected),
        _ => Err(unexpected()),
    }
}

fn settings<P: Port>(
    session: &mut Session<P>,
    request_type: RequestType,
) -> Result<pb::GlobalSettings> {
    match request(session, request_type)? {
        ResponseType::GetGlobalSettings(response) => response.settings.ok_or_else(unexpected),
        _ => Err(unexpected()),
    }
}

pub fn discard<P: Port>(session: &mut Session<P>) -> Result<()> {
    request(session, RequestType::Discard(pb::DiscardRequest {}))?;
    eprintln!("保存していない変更を破棄しました。");
    Ok(())
}

/// Works while the keyboard is locked, and with older firmware.
pub fn defaults<P: Port>(session: &mut Session<P>) -> Result<pb::GlobalSettings> {
    settings(
        session,
        RequestType::GetGlobalSettings(pb::GetGlobalSettingsRequest {}),
    )
}

pub fn require_api(settings: &pb::GlobalSettings) -> Result<()> {
    if settings.api_version == 0 {
        return Err(Error::failed(
            "このファームウェアでは、CLI からコンボを扱えません。ファームウェアを更新してください。",
        ));
    }
    Ok(())
}

/// Returns the number of slots.
pub fn slots<P: Port>(session: &mut Session<P>) -> Result<u32> {
    let settings = defaults(session)?;
    require_api(&settings)?;
    Ok(settings.max_combo)
}

/// Also returns an unused slot.
fn read<P: Port>(session: &mut Session<P>, slot: u32) -> Result<pb::Combo> {
    combo(
        session,
        RequestType::GetCombo(pb::GetComboRequest { index: slot }),
    )
}

/// Also returns an unused slot, but not one that does not exist.
pub fn find<P: Port>(session: &mut Session<P>, slot: u32) -> Result<pb::Combo> {
    let slots = slots(session)?;
    if slot >= slots {
        return Err(Error::usage(format!(
            "コンボの番号は 0〜{} で指定してください。",
            slots.saturating_sub(1)
        )));
    }
    read(session, slot)
}

pub fn unused(combo: &pb::Combo) -> bool {
    match combo.source() {
        ComboSource::Empty => true,
        // A deleted default.
        ComboSource::Overridden => combo.key_positions.is_empty(),
        _ => false,
    }
}

fn missing(slot: u32) -> Error {
    Error::failed(format!(
        "コンボ {slot} は登録されていません。作成するには combo add を使ってください。"
    ))
}

pub fn all<P: Port>(session: &mut Session<P>) -> Result<Vec<pb::Combo>> {
    let mut combos = Vec::new();
    for slot in 0..slots(session)? {
        let combo = read(session, slot)?;
        if !unused(&combo) {
            combos.push(combo);
        }
    }
    Ok(combos)
}

pub fn get<P: Port>(session: &mut Session<P>, slot: u32) -> Result<pb::Combo> {
    let combo = find(session, slot)?;
    if unused(&combo) {
        return Err(missing(slot));
    }
    Ok(combo)
}

/// Changes and stores one combo, or nothing.
pub fn change<P: Port>(
    session: &mut Session<P>,
    catalog: &Catalog,
    slot: u32,
    change: &Change,
    discard_unsaved: bool,
) -> Result<pb::Combo> {
    let mut before = find(session, slot)?;
    // Report mistakes before discarding anything.
    let mut apply = plan(catalog, &before, change)?;
    if before.unsaved && discard_unsaved {
        discard(session)?;
        before = read(session, slot)?;
        apply = plan(catalog, &before, change)?;
    }
    store(session, &before, apply)
}

/// Stores what `plan` returned for `before`, or nothing.
pub fn store<P: Port>(
    session: &mut Session<P>,
    before: &pb::Combo,
    apply: pb::ApplyComboRequest,
) -> Result<pb::Combo> {
    let error = match combo(session, RequestType::ApplyCombo(apply.clone())) {
        Err(error) if error.kind == Kind::Timeout => error,
        result => return result,
    };
    // The device may have stored the combo and only the response got lost.
    let unknown = || unknown(&error, "combo list");
    let actual = read(session, before.index).map_err(|_| unknown())?;
    if !actual.unsaved && is_stored(&apply, &actual) {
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

pub fn plan(
    catalog: &Catalog,
    before: &pb::Combo,
    change: &Change,
) -> Result<pb::ApplyComboRequest> {
    let slot = before.index;
    let mut apply = pb::ApplyComboRequest {
        index: slot,
        expected_revision: Some(before.revision),
        ..Default::default()
    };
    let assignments = match change {
        Change::Set(_) | Change::Delete if unused(before) => return Err(missing(slot)),
        Change::Add(_) if !unused(before) => {
            return Err(Error::failed(format!(
                "コンボ {slot} は登録済みです。変更するには combo set を使ってください。"
            )));
        }
        Change::Delete => {
            apply.reset = true;
            return Ok(apply);
        }
        Change::Add(assignments) | Change::Set(assignments) => assignments,
    };
    for Assignment { key, value } in *assignments {
        if key == "binding" {
            let binding = catalog
                .parse_any_binding(value)
                .map_err(|reason| at(key, &reason))?;
            apply.behavior = Some(pb::BehaviorBinding {
                behavior_id: binding.behavior_id,
                param1: binding.param1,
                param2: binding.param2,
            });
        } else {
            assign(&mut apply, key, value).map_err(|reason| at(key, &reason))?;
        }
    }
    Ok(apply)
}

/// The combo after `store`, unless it is deleted.
pub fn planned(before: &pb::Combo, apply: &pb::ApplyComboRequest) -> pb::Combo {
    let mut combo = before.clone();
    if unused(before) {
        combo = pb::Combo {
            index: before.index,
            enabled: true,
            ..Default::default()
        };
    }
    if !apply.key_positions.is_empty() {
        combo.key_positions = apply.key_positions.clone();
    }
    combo.behavior = apply.behavior.or(combo.behavior);
    if let Some(name) = &apply.name {
        combo.name = name.clone();
    }
    let set = |to: &mut u32, from: Option<u32>| *to = from.unwrap_or(*to);
    set(&mut combo.layer_mask, apply.layer_mask);
    set(&mut combo.timeout_ms, apply.timeout_ms);
    set(
        &mut combo.require_prior_idle_ms,
        apply.require_prior_idle_ms,
    );
    combo.enabled = apply.enabled.unwrap_or(combo.enabled);
    combo.slow_release_override = apply
        .slow_release_override
        .unwrap_or(combo.slow_release_override);
    combo
}

fn is_stored(apply: &pb::ApplyComboRequest, combo: &pb::Combo) -> bool {
    fn same<T: PartialEq>(wanted: &Option<T>, actual: &T) -> bool {
        wanted.as_ref().is_none_or(|wanted| wanted == actual)
    }
    if apply.reset {
        // A compile-time default may take the place of the deleted combo.
        return matches!(combo.source(), ComboSource::Empty | ComboSource::Default);
    }
    (apply.key_positions.is_empty() || apply.key_positions == sorted(&combo.key_positions))
        && (apply.behavior.is_none() || apply.behavior == combo.behavior)
        && same(&apply.name, &combo.name)
        && same(&apply.layer_mask, &combo.layer_mask)
        && same(&apply.enabled, &combo.enabled)
        && same(&apply.timeout_ms, &combo.timeout_ms)
        && same(&apply.require_prior_idle_ms, &combo.require_prior_idle_ms)
        && same(&apply.slow_release_override, &combo.slow_release_override)
}

fn sorted(positions: &[u32]) -> Vec<u32> {
    let mut positions = positions.to_vec();
    positions.sort_unstable();
    positions
}

pub fn plan_defaults(assignments: &[Assignment]) -> Result<pb::ApplyGlobalSettingsRequest> {
    let mut apply = pb::ApplyGlobalSettingsRequest::default();
    for Assignment { key, value } in assignments {
        let result = match key.as_str() {
            "timeout_ms" => parse_ms(value, 1).map(|ms| apply.timeout_ms = Some(ms)),
            "slow_release" => parse_bool(value).map(|on| apply.slow_release = Some(on)),
            _ => parse_ms(value, 0).map(|ms| apply.require_prior_idle_ms = Some(ms)),
        };
        result.map_err(|reason| at(key, &reason))?;
    }
    Ok(apply)
}

/// Changes and stores all the values, or none of them.
pub fn set_defaults<P: Port>(
    session: &mut Session<P>,
    assignments: &[Assignment],
    discard_unsaved: bool,
) -> Result<pb::GlobalSettings> {
    let apply = plan_defaults(assignments)?;
    let mut before = defaults(session)?;
    require_api(&before)?;
    if before.unsaved && discard_unsaved {
        discard(session)?;
        before = defaults(session)?;
    }
    store_defaults(session, &before, apply)
}

/// The settings after `store_defaults`.
pub fn planned_defaults(
    before: &pb::GlobalSettings,
    apply: &pb::ApplyGlobalSettingsRequest,
) -> pb::GlobalSettings {
    pb::GlobalSettings {
        timeout_ms: apply.timeout_ms.unwrap_or(before.timeout_ms),
        slow_release: apply.slow_release.unwrap_or(before.slow_release),
        require_prior_idle_ms: apply
            .require_prior_idle_ms
            .unwrap_or(before.require_prior_idle_ms),
        ..*before
    }
}

/// Stores all the values if the settings are still `before`, or none of them.
pub fn store_defaults<P: Port>(
    session: &mut Session<P>,
    before: &pb::GlobalSettings,
    mut apply: pb::ApplyGlobalSettingsRequest,
) -> Result<pb::GlobalSettings> {
    apply.expected_revision = Some(before.revision);

    let error = match settings(session, RequestType::ApplyGlobalSettings(apply)) {
        Err(error) if error.kind == Kind::Timeout => error,
        result => return result,
    };
    let unknown = || unknown(&error, "combo defaults get");
    let actual = defaults(session).map_err(|_| unknown())?;
    let stored = apply.timeout_ms.is_none_or(|ms| ms == actual.timeout_ms)
        && apply
            .slow_release
            .is_none_or(|on| on == actual.slow_release)
        && apply
            .require_prior_idle_ms
            .is_none_or(|ms| ms == actual.require_prior_idle_ms);
    if stored && !actual.unsaved {
        Ok(actual)
    } else if actual.revision == before.revision {
        Err(Error::failed(format!("{error} 設定は変わっていません。")))
    } else {
        Err(unknown())
    }
}

/// Why the combo cannot run.
pub fn problem(combo: &pb::Combo) -> Option<&'static str> {
    if combo.key_positions.is_empty() {
        Some(
            "保存形式が異なるため、内容を読み取れません。positions と binding を設定し直すか、削除してください。",
        )
    } else if combo.behavior.unwrap_or_default().behavior_id == 0 {
        Some(
            "割り当てた動作がファームウェアにありません。binding を設定し直すか、削除してください。",
        )
    } else {
        None
    }
}

fn binding(combo: &pb::Combo, catalog: &Catalog) -> Option<String> {
    let behavior = combo.behavior.filter(|it| it.behavior_id != 0)?;
    Some(catalog.format_binding(&Binding {
        behavior_id: behavior.behavior_id,
        param1: behavior.param1,
        param2: behavior.param2,
    }))
}

fn layers(mask: u32) -> Vec<u32> {
    (0..LAYERS).filter(|layer| mask & 1 << layer != 0).collect()
}

fn join(numbers: &[u32]) -> String {
    let texts: Vec<_> = numbers.iter().map(u32::to_string).collect();
    texts.join(",")
}

/// Lines that can be used as arguments of `set` and `add`. Leaves out what cannot be read.
pub fn to_text(combo: &pb::Combo, catalog: &Catalog) -> String {
    let positions = sorted(&combo.key_positions);
    let layers = match combo.layer_mask {
        0 => "all".to_owned(),
        mask => join(&layers(mask)),
    };
    let slow_release = match combo.slow_release_override() {
        SlowReleaseOverride::Inherit => "default",
        SlowReleaseOverride::On => "true",
        SlowReleaseOverride::Off => "false",
    };
    let values = [
        Some(combo.name.clone()),
        (!positions.is_empty()).then(|| join(&positions)),
        binding(combo, catalog),
        Some(layers),
        Some(combo.enabled.to_string()),
        Some(combo.timeout_ms.to_string()),
        Some(combo.require_prior_idle_ms.to_string()),
        Some(slow_release.to_owned()),
    ];
    let mut text = String::new();
    for (key, value) in SETTINGS.iter().zip(values) {
        if let Some(value) = value {
            let _ = writeln!(text, "{key}={value}");
        }
    }
    text
}

pub fn to_json(combo: &pb::Combo, catalog: &Catalog) -> Json {
    let settings = (!unused(combo)).then(|| {
        json!({
            "name": combo.name,
            "positions": sorted(&combo.key_positions),
            "binding": binding(combo, catalog),
            "layers": (combo.layer_mask != 0).then(|| layers(combo.layer_mask)),
            "enabled": combo.enabled,
            "timeout_ms": combo.timeout_ms,
            "require_prior_idle_ms": combo.require_prior_idle_ms,
            "slow_release": match combo.slow_release_override() {
                SlowReleaseOverride::Inherit => None,
                value => Some(value == SlowReleaseOverride::On),
            },
        })
    });
    json!({
        "slot": combo.index,
        "unsaved": combo.unsaved,
        "settings": settings,
    })
}

pub fn list_text(combos: &[pb::Combo], catalog: &Catalog) -> String {
    let mut text = String::new();
    for combo in combos {
        let state = match (combo.unsaved, combo.enabled) {
            (true, _) => "未保存",
            (false, true) => "有効  ",
            (false, false) => "無効  ",
        };
        let positions = join(&sorted(&combo.key_positions));
        let binding = binding(combo, catalog).unwrap_or_else(|| "動作なし".to_owned());
        let line = format!(
            "{:>2}  {state}  {positions} → {binding}  {}",
            combo.index, combo.name
        );
        let _ = writeln!(text, "{}", line.trim_end());
    }
    text
}

pub fn defaults_text(settings: &pb::GlobalSettings) -> String {
    format!(
        "timeout_ms={}\nslow_release={}\nrequire_prior_idle_ms={}\n",
        settings.timeout_ms, settings.slow_release, settings.require_prior_idle_ms
    )
}

pub fn defaults_json(settings: &pb::GlobalSettings) -> Json {
    json!({
        "timeout_ms": settings.timeout_ms,
        "slow_release": settings.slow_release,
        "require_prior_idle_ms": settings.require_prior_idle_ms,
    })
}
