//! The keymap, which ZMK itself stores.
//!
//! Unlike the other settings it has no request that stores a change completely or not at all.
//! `docs/keymap-design.md` explains the steps here and what is left when one fails.

use std::collections::BTreeSet;

use serde_json::{Value as Json, json};

use crate::behavior::Catalog;
use crate::error::{Error, Kind, Result, device_error};
use crate::proto::runtime_behaviors::Binding;
use crate::proto::trackball::ErrorCode;
use crate::proto::zmk::keymap as pb;
use crate::session::{Port, Session, unexpected};
use pb::request::RequestType;
use pb::response::ResponseType;

const UNCHANGED: &str = "設定は変わっていません。";
const UNKNOWN: &str = "キーマップが変わったか確認できませんでした。キーボードを再起動してから、rokibo keymap get で確認してください。";

/// A key position and its binding, as written by the user.
pub type Assignment = (u32, String);

/// Reads `<position>=<binding>`, each position once.
pub fn parse(settings: &[String]) -> Result<Vec<Assignment>> {
    let mut positions = BTreeSet::new();
    let mut assignments = Vec::new();
    for text in settings {
        let (position, binding) = text
            .split_once('=')
            .and_then(|(position, binding)| Some((position.trim().parse().ok()?, binding)))
            .ok_or_else(|| {
                Error::usage(format!(
                    "{text} は 30=key:ESC のように、位置=動作 の形で指定してください。"
                ))
            })?;
        if !positions.insert(position) {
            return Err(Error::usage(format!(
                "位置 {position} が2回以上指定されています。"
            )));
        }
        assignments.push((position, binding.to_owned()));
    }
    assignments.sort();
    Ok(assignments)
}

pub fn read<P: Port>(session: &mut Session<P>) -> Result<pb::Keymap> {
    match session.keymap(RequestType::GetKeymap(true))? {
        ResponseType::GetKeymap(keymap) => Ok(keymap),
        _ => Err(unexpected()),
    }
}

/// Whether the device has unsaved changes. ZMK does not count layer names.
pub fn unsaved<P: Port>(session: &mut Session<P>) -> Result<bool> {
    match session.keymap(RequestType::CheckUnsavedChanges(true))? {
        ResponseType::CheckUnsavedChanges(unsaved) => Ok(unsaved),
        _ => Err(unexpected()),
    }
}

/// Goes back to the stored keymap. A layer name that was never stored keeps its current value.
pub fn discard<P: Port>(session: &mut Session<P>) -> Result<()> {
    match session.keymap(RequestType::DiscardChanges(true))? {
        ResponseType::DiscardChanges(true) => Ok(()),
        _ => Err(unexpected()),
    }
}

fn save<P: Port>(session: &mut Session<P>) -> Result<()> {
    use pb::{SaveChangesErrorCode as Code, save_changes_response::Result as Saved};
    let timeout = std::mem::replace(&mut session.timeout, session.save_timeout);
    let response = session.keymap(RequestType::SaveChanges(true));
    session.timeout = timeout;
    match response? {
        ResponseType::SaveChanges(response) => match response.result {
            Some(Saved::Ok(true)) => Ok(()),
            Some(Saved::Err(code)) if code == Code::SaveChangesErrNoSpace as i32 => Err(
                Error::failed("機器の保存領域が足りないため、保存に失敗しました。"),
            ),
            _ => Err(Error::failed("機器が保存に失敗しました。")),
        },
        _ => Err(unexpected()),
    }
}

pub fn layer(keymap: &pb::Keymap, id: u32) -> Result<&pb::Layer> {
    keymap
        .layers
        .iter()
        .find(|layer| layer.id == id)
        .ok_or_else(|| {
            let mut ids: Vec<_> = keymap.layers.iter().map(|layer| layer.id).collect();
            ids.sort_unstable();
            let ids: Vec<_> = ids.iter().map(u32::to_string).collect();
            Error::usage(format!(
                "レイヤー {id} はありません。次の番号で指定してください: {}",
                ids.join("、")
            ))
        })
}

fn binding(layer: &pb::Layer, position: u32) -> Result<pb::BehaviorBinding> {
    layer
        .bindings
        .get(position as usize)
        .copied()
        .ok_or_else(|| {
            Error::usage(match layer.bindings.len() {
                0 => "このレイヤーにキーはありません。".to_owned(),
                count => format!(
                    "位置 {position} はありません。0〜{}で指定してください。",
                    count - 1
                ),
            })
        })
}

/// The bindings at `positions`, or all of them.
pub fn select(layer: &pb::Layer, positions: &[u32]) -> Result<Vec<(u32, pb::BehaviorBinding)>> {
    if positions.is_empty() {
        return Ok((0..).zip(layer.bindings.iter().copied()).collect());
    }
    positions
        .iter()
        .map(|&position| Ok((position, binding(layer, position)?)))
        .collect()
}

/// Refuses to save another client's changes, or drops them if told to.
/// Returns whether the keymap has to be read again.
fn clear_unsaved<P: Port>(session: &mut Session<P>, discard_unsaved: bool) -> Result<bool> {
    if !unsaved(session)? {
        return Ok(false);
    }
    if !discard_unsaved {
        return Err(device_error(ErrorCode::UnsavedChanges.into(), ""));
    }
    discard(session)?;
    Ok(true)
}

/// A key to change, from `plan`.
pub struct Change {
    position: u32,
    before: pb::BehaviorBinding,
    after: pb::BehaviorBinding,
}

/// Changes and stores the bindings of one layer. Returns the layer as the device has it.
pub fn set<P: Port>(
    session: &mut Session<P>,
    catalog: &Catalog,
    id: u32,
    assignments: &[Assignment],
    discard_unsaved: bool,
) -> Result<pb::Layer> {
    let mut before = layer(&read(session)?, id)?.clone();
    // Report mistakes before discarding anything.
    let mut changes = plan(catalog, &before, assignments)?;
    if clear_unsaved(session, discard_unsaved)? {
        before = layer(&read(session)?, id)?.clone();
        changes = plan(catalog, &before, assignments)?;
    }
    if changes.is_empty() {
        return Ok(before);
    }
    store(session, catalog, id, &changes)
}

/// Checks the assignments and returns the keys that differ.
pub fn plan(
    catalog: &Catalog,
    layer: &pb::Layer,
    assignments: &[Assignment],
) -> Result<Vec<Change>> {
    let mut changes = Vec::new();
    for (position, text) in assignments {
        let before = binding(layer, *position)?;
        // The keyboard may not accept its own binding from a client.
        if format_binding(&before, catalog) == *text {
            continue;
        }
        let parsed = catalog
            .parse_any_binding(text)
            .map_err(|error| Error::usage(format!("位置 {position}: {error}")))?;
        let after = pb::BehaviorBinding {
            behavior_id: parsed.behavior_id as i32,
            param1: parsed.param1,
            param2: parsed.param2,
        };
        if before != after {
            changes.push(Change {
                position: *position,
                before,
                after,
            });
        }
    }
    Ok(changes)
}

/// The layer after `store`.
pub fn planned(layer: &pb::Layer, changes: &[Change]) -> pb::Layer {
    let mut after = layer.clone();
    for change in changes {
        after.bindings[change.position as usize] = change.after;
    }
    after
}

/// Refuses to go on if another client has changed the keys, or left changes unsaved.
pub fn check_unchanged<P: Port>(
    session: &mut Session<P>,
    id: u32,
    changes: &[Change],
) -> Result<()> {
    clear_unsaved(session, false)?;
    let keymap = read(session)?;
    let now = layer(&keymap, id)?;
    if changes
        .iter()
        .all(|change| has(now, change.position, change.before))
    {
        Ok(())
    } else {
        Err(device_error(ErrorCode::Conflict.into(), ""))
    }
}

/// Stores the keys one by one. There have to be no unsaved changes.
pub fn store<P: Port>(
    session: &mut Session<P>,
    catalog: &Catalog,
    id: u32,
    changes: &[Change],
) -> Result<pb::Layer> {
    for change in changes {
        if let Err(error) = set_binding(session, id, change) {
            return revert(session, catalog, id, changes, error);
        }
    }
    if let Err(error) = save(session) {
        // If only the response got lost, nothing is unsaved any more. The bindings alone do not
        // tell, as the device returns them before they are stored, too.
        if error.kind != Kind::Timeout || unsaved(session).map_err(|_| unknown(&error))? {
            return revert(session, catalog, id, changes, error);
        }
    }
    let failed = |error: Error| unknown(&error);
    let after = layer(&read(session).map_err(failed)?, id)
        .map_err(failed)?
        .clone();
    if !changes
        .iter()
        .all(|change| has(&after, change.position, change.after))
    {
        return Err(Error::new(
            Kind::Conflict,
            "保存した後に、ほかのアプリがキーマップを変えました。rokibo keymap get で確認してください。",
        ));
    }
    Ok(after)
}

fn has(layer: &pb::Layer, position: u32, wanted: pb::BehaviorBinding) -> bool {
    layer.bindings.get(position as usize) == Some(&wanted)
}

fn set_binding<P: Port>(session: &mut Session<P>, layer_id: u32, change: &Change) -> Result<()> {
    use pb::SetLayerBindingResponse as Code;
    let request = RequestType::SetLayerBinding(pb::SetLayerBindingRequest {
        layer_id,
        key_position: change.position as i32,
        binding: Some(change.after),
    });
    let ResponseType::SetLayerBinding(code) = session.keymap(request)? else {
        return Err(unexpected());
    };
    let reason = match Code::try_from(code) {
        Ok(Code::SetLayerBindingRespOk) => return Ok(()),
        Ok(Code::SetLayerBindingRespInvalidLocation) => "位置",
        Ok(Code::SetLayerBindingRespInvalidBehavior) => "動作",
        Ok(Code::SetLayerBindingRespInvalidParameters) => "動作の引数",
        Err(_) => "割り当て",
    };
    Err(Error::usage(format!(
        "位置 {} の{reason}を機器が受け付けませんでした。",
        change.position
    )))
}

/// Drops what `error` left unsaved and reports which keys changed anyway, as the device stores
/// them one by one.
fn revert<P: Port>(
    session: &mut Session<P>,
    catalog: &Catalog,
    id: u32,
    changes: &[Change],
    error: Error,
) -> Result<pb::Layer> {
    let stored = discard(session).and_then(|()| read(session));
    let stored = stored.map_err(|_| unknown(&error))?;
    let stored = layer(&stored, id).map_err(|_| unknown(&error))?;
    let (changed, rest): (Vec<_>, Vec<_>) = changes
        .iter()
        .partition(|change| has(stored, change.position, change.after));
    if rest.is_empty() {
        return Ok(stored.clone());
    }
    if rest
        .iter()
        .any(|change| !has(stored, change.position, change.before))
    {
        return Err(unknown(&error));
    }
    if changed.is_empty() {
        return Err(Error::new(
            match error.kind {
                Kind::Usage => Kind::Usage,
                _ => Kind::Failed,
            },
            format!("{error} {UNCHANGED}"),
        ));
    }
    let list = |changes: &[&Change]| {
        let lines = changes.iter().map(|change| {
            let binding = stored.bindings[change.position as usize];
            format!("  {}", format_key(change.position, &binding, catalog))
        });
        lines.collect::<Vec<_>>().join("\n")
    };
    Err(Error::new(
        Kind::Unknown,
        format!(
            "{error} 一部のキーだけが変わりました。\n変わったキー:\n{}\n元のままのキー:\n{}",
            list(&changed),
            list(&rest)
        ),
    ))
}

fn unknown(error: &Error) -> Error {
    Error::new(Kind::Unknown, format!("{error} {UNKNOWN}"))
}

pub fn check_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::usage("レイヤー名を空にはできません。"));
    }
    if name.chars().any(char::is_control) {
        return Err(Error::usage("レイヤー名に改行などの制御文字は使えません。"));
    }
    Ok(())
}

/// Changes and stores the name of a layer.
pub fn rename<P: Port>(
    session: &mut Session<P>,
    id: u32,
    name: &str,
    discard_unsaved: bool,
) -> Result<pb::Layer> {
    check_name(name)?;
    let mut keymap = read(session)?;
    layer(&keymap, id)?;
    check_name_length(&keymap, name)?;
    if clear_unsaved(session, discard_unsaved)? {
        keymap = read(session)?;
    }
    // Store even the current name: it may be another client's unsaved change, which ZMK does not
    // report.
    store_name(session, layer(&keymap, id)?, name)
}

pub fn check_name_length(keymap: &pb::Keymap, name: &str) -> Result<()> {
    // The device counts the terminating zero.
    let limit = (keymap.max_layer_name_length as usize).saturating_sub(1);
    if name.len() > limit {
        return Err(Error::usage(format!(
            "レイヤー名は UTF-8 で{limit}バイト以内にしてください（日本語は約{}文字）。",
            limit / 3
        )));
    }
    Ok(())
}

/// Refuses to go on if another client has changed the name, or left changes unsaved.
pub fn check_name_unchanged<P: Port>(session: &mut Session<P>, before: &pb::Layer) -> Result<()> {
    clear_unsaved(session, false)?;
    if layer(&read(session)?, before.id)?.name == before.name {
        Ok(())
    } else {
        Err(device_error(ErrorCode::Conflict.into(), ""))
    }
}

/// Stores a name that `check_name_length` accepts. There have to be no unsaved changes.
pub fn store_name<P: Port>(
    session: &mut Session<P>,
    before: &pb::Layer,
    name: &str,
) -> Result<pb::Layer> {
    if let Err(error) = set_name(session, before.id, name) {
        return Err(revert_name(session, before, error));
    }
    match save(session) {
        Ok(()) => {}
        // Nothing tells whether the name was stored.
        Err(error) if error.kind == Kind::Timeout => return Err(unknown(&error)),
        Err(error) => return Err(revert_name(session, before, error)),
    }
    Ok(pb::Layer {
        name: name.to_owned(),
        ..before.clone()
    })
}

fn set_name<P: Port>(session: &mut Session<P>, layer_id: u32, name: &str) -> Result<()> {
    let request = RequestType::SetLayerProps(pb::SetLayerPropsRequest {
        layer_id,
        name: name.to_owned(),
    });
    match session.keymap(request)? {
        ResponseType::SetLayerProps(code)
            if code == pb::SetLayerPropsResponse::SetLayerPropsRespOk as i32 =>
        {
            Ok(())
        }
        ResponseType::SetLayerProps(_) => {
            Err(Error::usage("レイヤー名を機器が受け付けませんでした。"))
        }
        _ => Err(unexpected()),
    }
}

fn revert_name<P: Port>(session: &mut Session<P>, before: &pb::Layer, error: Error) -> Error {
    let mut restore = || {
        discard(session)?;
        if layer(&read(session)?, before.id)?.name != before.name {
            set_name(session, before.id, &before.name)?;
        }
        Ok::<_, Error>(layer(&read(session)?, before.id)?.name == before.name)
    };
    match restore() {
        Ok(true) => Error::new(
            match error.kind {
                Kind::Usage => Kind::Usage,
                _ => Kind::Failed,
            },
            format!("{error} {UNCHANGED}"),
        ),
        _ => unknown(&error),
    }
}

fn format_binding(binding: &pb::BehaviorBinding, catalog: &Catalog) -> String {
    catalog.format_binding(&Binding {
        behavior_id: binding.behavior_id as u32,
        param1: binding.param1,
        param2: binding.param2,
    })
}

fn format_key(position: u32, binding: &pb::BehaviorBinding, catalog: &Catalog) -> String {
    format!("{position}={}", format_binding(binding, catalog))
}

pub fn to_text(keys: &[(u32, pb::BehaviorBinding)], catalog: &Catalog) -> String {
    keys.iter()
        .map(|(position, binding)| format_key(*position, binding, catalog) + "\n")
        .collect()
}

/// The name and all keys. Leaves out a missing name, which cannot be stored.
pub fn layer_settings_text(layer: &pb::Layer, catalog: &Catalog) -> Result<String> {
    let name = match layer.name.as_str() {
        "" => String::new(),
        name => format!("name={name}\n"),
    };
    Ok(name + &to_text(&select(layer, &[])?, catalog))
}

pub fn to_json(layer: &pb::Layer, keys: &[(u32, pb::BehaviorBinding)], catalog: &Catalog) -> Json {
    let keys = keys.iter().map(|(position, binding)| {
        json!({ "position": position, "binding": format_binding(binding, catalog) })
    });
    json!({
        "layer": layer.id,
        "name": layer.name,
        "keys": keys.collect::<Vec<_>>(),
    })
}

pub fn layer_text(layer: &pb::Layer) -> String {
    format!("{}  {}", layer.id, layer.name)
        .trim_end()
        .to_owned()
}

pub fn layer_json(layer: &pb::Layer) -> Json {
    json!({ "layer": layer.id, "name": layer.name })
}
