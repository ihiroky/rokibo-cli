//! Key behaviors of the `ihiroky__runtime_behaviors` subsystem.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde_json::{Value as Json, json};

use crate::error::{Error, Kind as ErrorKind, Result, device_error};
use crate::keys;
use crate::proto::runtime_behaviors as pb;
use crate::proto::zmk::behaviors::{
    BehaviorParameterValueDescription, behavior_parameter_value_description::ValueType,
};
use crate::session::{Port, Session, unexpected};
use pb::request::RequestType;
use pb::response::ResponseType;
use pb::rules::Kind as Rules;

pub const SUBSYSTEM: &str = "ihiroky__runtime_behaviors";
const KEY_PRESS: &str = "Key Press";
const MAX_NAME_BYTES: usize = 32;
const DEFAULT_TAPPING_TERM_MS: u32 = 200;
const FLAVORS: [(pb::Flavor, &str); 4] = [
    (pb::Flavor::HoldPreferred, "hold-preferred"),
    (pb::Flavor::Balanced, "balanced"),
    (pb::Flavor::TapPreferred, "tap-preferred"),
    (pb::Flavor::TapUnlessInterrupted, "tap-unless-interrupted"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    HoldTap,
    ModMorph,
    TapDance,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::HoldTap => "hold-tap",
            Kind::ModMorph => "mod-morph",
            Kind::TapDance => "tap-dance",
        }
    }

    fn settings(self) -> &'static [&'static str] {
        match self {
            Kind::HoldTap => &[
                "name",
                "tapping_term_ms",
                "quick_tap_ms",
                "require_prior_idle_ms",
                "flavor",
                "hold_while_undecided",
                "hold_while_undecided_linger",
                "retro_tap",
                "hold_trigger_on_release",
                "hold",
                "tap",
            ],
            Kind::ModMorph => &["name", "normal", "morph", "mods", "keep_mods"],
            Kind::TapDance => &["name", "tapping_term_ms", "bindings"],
        }
    }

    fn definition(self) -> Option<pb::DefinitionKind> {
        match self {
            Kind::HoldTap => None,
            Kind::ModMorph => Some(pb::DefinitionKind::ModMorph),
            Kind::TapDance => Some(pb::DefinitionKind::TapDance),
        }
    }
}

/// A tap dance or mod-morph by its definition ID, or a hold-tap by its name.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Definition(Kind, u32),
    HoldTap(String),
}

impl Target {
    pub fn kind(&self) -> Kind {
        match self {
            Target::Definition(kind, _) => *kind,
            Target::HoldTap(_) => Kind::HoldTap,
        }
    }
}

impl FromStr for Target {
    type Err = String;

    fn from_str(text: &str) -> std::result::Result<Self, String> {
        for kind in [Kind::ModMorph, Kind::TapDance] {
            if let Some(id) = text
                .strip_prefix(kind.name())
                .and_then(|rest| rest.strip_prefix(':'))
            {
                return id
                    .parse()
                    .map(|id| Target::Definition(kind, id))
                    .map_err(|_| {
                        format!(
                            "{text} の番号を読めません。{}:0 のように指定してください。",
                            kind.name()
                        )
                    });
            }
        }
        if text.is_empty() {
            return Err("対象を指定してください。".to_owned());
        }
        Ok(Target::HoldTap(text.to_owned()))
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Target::Definition(kind, id) => write!(f, "{}:{id}", kind.name()),
            Target::HoldTap(name) => f.write_str(name),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Assignment {
    pub key: String,
    pub value: String,
}

impl FromStr for Assignment {
    type Err = String;

    fn from_str(text: &str) -> std::result::Result<Self, String> {
        let (key, value) = text
            .split_once('=')
            .ok_or("KEY=VALUE の形で指定してください。")?;
        Ok(Self {
            key: key.to_owned(),
            value: value.to_owned(),
        })
    }
}

/// Finds mistakes that do not depend on the keyboard.
pub fn check(target: &Target, assignments: &[Assignment], adding: bool) -> Result<()> {
    let kind = target.kind();
    if adding && kind == Kind::HoldTap {
        return Err(Error::usage(
            "add で作れるのは tap-dance:番号 と mod-morph:番号 です。Hold-Tap は、予備の Runtime Hold-Tap を set で変更してください。",
        ));
    }
    for (index, Assignment { key, value }) in assignments.iter().enumerate() {
        if !kind.settings().contains(&key.as_str()) {
            return Err(Error::usage(format!(
                "{} に {key} という設定はありません。使える設定: {}",
                kind.name(),
                kind.settings().join("、")
            )));
        }
        if assignments[..index].iter().any(|other| other.key == *key) {
            return Err(Error::usage(format!("{key} を2回指定しています。")));
        }
        check_value(kind, key, value).map_err(|reason| Error::usage(format!("{key}: {reason}")))?;
    }
    if adding {
        let required: &[&str] = if kind == Kind::TapDance {
            &["bindings"]
        } else {
            &["normal", "morph", "mods"]
        };
        if let Some(missing) = required
            .iter()
            .find(|key| !assignments.iter().any(|other| other.key == **key))
        {
            return Err(Error::usage(format!("{missing} を指定してください。")));
        }
    }
    Ok(())
}

type Parsed<T> = std::result::Result<T, String>;

fn check_value(kind: Kind, key: &str, value: &str) -> Parsed<()> {
    match key {
        "name" => check_name(value),
        "tapping_term_ms" => parse_ms(value, max_term(kind)).map(drop),
        "quick_tap_ms" | "require_prior_idle_ms" => parse_optional_ms(value).map(drop),
        "flavor" => parse_flavor(value).map(drop),
        "mods" | "keep_mods" => keys::parse_mods(value).map(drop),
        // The names of behaviors are only known to the keyboard.
        "hold" | "tap" | "normal" | "morph" | "bindings" => Ok(()),
        _ => parse_bool(value).map(drop),
    }
}

fn check_name(name: &str) -> Parsed<()> {
    if name.len() > MAX_NAME_BYTES {
        return Err(format!(
            "名前は UTF-8 で {MAX_NAME_BYTES} バイトまでです（日本語は1文字3バイト）。"
        ));
    }
    if name.chars().any(char::is_control) {
        return Err("名前に改行などの制御文字は使えません。".to_owned());
    }
    Ok(())
}

fn max_term(kind: Kind) -> u32 {
    // What the firmware stores.
    if kind == Kind::TapDance {
        u16::MAX.into()
    } else {
        i16::MAX as u32
    }
}

fn parse_ms(text: &str, max: u32) -> Parsed<u32> {
    text.parse()
        .ok()
        .filter(|ms| *ms <= max)
        .ok_or_else(|| format!("0〜{max} の整数（ミリ秒）で指定してください。"))
}

fn parse_optional_ms(text: &str) -> Parsed<i32> {
    if text == "none" {
        return Ok(-1);
    }
    parse_ms(text, i16::MAX as u32)
        .map(|ms| ms as i32)
        .map_err(|reason| format!("{reason}無効にするには none を指定します。"))
}

fn parse_flavor(text: &str) -> Parsed<pb::Flavor> {
    FLAVORS
        .iter()
        .find_map(|(flavor, name)| (*name == text).then_some(*flavor))
        .ok_or_else(|| {
            format!(
                "{} のどれかを指定してください。",
                FLAVORS.map(|(_, name)| name).join("、")
            )
        })
}

pub fn parse_bool(text: &str) -> Parsed<bool> {
    text.parse()
        .map_err(|_| "true か false を指定してください。".to_owned())
}

/// A behavior as ZMK reports it. Reading this needs an unlocked keyboard.
struct Details {
    name: String,
    takes_key: [bool; 2],
}

/// The behaviors of the connected keyboard.
pub struct Catalog {
    list: pb::ListBehaviorsResponse,
    details: BTreeMap<u32, Details>,
}

impl Catalog {
    pub fn read<P: Port>(session: &mut Session<P>) -> Result<Self> {
        let list = list(session)?;
        let mut details = BTreeMap::new();
        for id in session.behavior_ids()? {
            let behavior = session.behavior_details(id)?;
            let is_key = |values: &[BehaviorParameterValueDescription]| {
                values
                    .iter()
                    .any(|value| matches!(value.value_type, Some(ValueType::HidUsage(_))))
            };
            let takes_key = [
                behavior.metadata.iter().any(|set| is_key(&set.param1)),
                behavior.metadata.iter().any(|set| is_key(&set.param2)),
            ];
            details.insert(
                id,
                Details {
                    name: behavior.display_name,
                    takes_key,
                },
            );
        }
        Ok(Self { list, details })
    }

    fn is_runtime(&self, id: u32) -> bool {
        self.list.behavior_ids.contains(&id)
            || self
                .list
                .definition_sets
                .iter()
                .any(|set| set.behavior_id == id)
    }

    fn definition_set(&self, kind: Kind) -> Option<&pb::DefinitionSet> {
        self.list
            .definition_sets
            .iter()
            .find(|set| Some(set.kind()) == kind.definition())
    }

    /// A name that `behavior_id` reads back, or the ID if the name does not work.
    fn name(&self, id: u32) -> String {
        match self.details.get(&id) {
            Some(Details { name, .. })
                if !name.contains([',', ':'])
                    && name.trim() == name
                    && self.behavior_id(name) == Ok(id) =>
            {
                name.clone()
            }
            _ => format!("#{id}"),
        }
    }

    fn behavior_id(&self, text: &str) -> Parsed<u32> {
        if let Some(id) = text.strip_prefix('#') {
            return id
                .parse()
                .ok()
                .filter(|id| self.details.contains_key(id))
                .ok_or_else(|| format!("動作 {text} はありません。"));
        }
        let ids: Vec<_> = self
            .details
            .iter()
            .filter(|(_, details)| details.name == text)
            .map(|(id, _)| *id)
            .collect();
        match ids[..] {
            [id] => Ok(id),
            [] => Err(format!(
                "動作 {text} はありません。{KEY_PRESS} や Momentary Layer のように、Studio に表示される名前で指定してください。"
            )),
            _ => Err(ambiguous(text, &ids)),
        }
    }

    /// Reads a binding for use inside another behavior.
    fn parse_binding(&self, text: &str) -> Parsed<pb::Binding> {
        let binding = self.parse_any_binding(text)?;
        if self.is_runtime(binding.behavior_id) {
            return Err(format!(
                "{text} は割り当てられません。Hold-Tap、Tap Dance、Mod-Morph の中では使えない動作です。"
            ));
        }
        Ok(binding)
    }

    /// Reads `key:<key>` or `<behavior>[:<parameter>[:<parameter>]]`.
    pub fn parse_any_binding(&self, text: &str) -> Parsed<pb::Binding> {
        let text = text.trim();
        let (behavior_id, params) = match text.strip_prefix("key:") {
            Some(key) => (self.behavior_id(KEY_PRESS)?, Some(key)),
            None => {
                let (name, params) = text
                    .split_once(':')
                    .map_or((text, None), |(name, params)| (name, Some(params)));
                (self.behavior_id(name)?, params)
            }
        };
        let takes_key = self.details[&behavior_id].takes_key;
        let params: Vec<_> = params.map_or_else(Vec::new, |params| params.split(':').collect());
        if params.len() > 2 {
            return Err(format!("{text} の引数は2つまでです。"));
        }
        let param = |index: usize| match params.get(index) {
            Some(param) if takes_key[index] => keys::parse(param),
            Some(param) => keys::number(param)
                .ok_or_else(|| format!("{text} の引数 {param} は番号で指定してください。")),
            None if takes_key[index] && index == 0 => Err(format!(
                "{text} にはキーの指定が必要です。key:ESC のように指定してください。"
            )),
            None => Ok(0),
        };
        Ok(pb::Binding {
            behavior_id,
            param1: param(0)?,
            param2: param(1)?,
        })
    }

    pub fn format_binding(&self, binding: &pb::Binding) -> String {
        let id = binding.behavior_id;
        let takes_key = self.details.get(&id).map_or([false; 2], |it| it.takes_key);
        let param = |index: usize, value: u32| {
            if takes_key[index] {
                keys::format(value)
            } else {
                value.to_string()
            }
        };
        let name = self.name(id);
        let first = param(0, binding.param1);
        if binding.param2 != 0 {
            format!("{name}:{first}:{}", param(1, binding.param2))
        } else if name == KEY_PRESS {
            format!("key:{first}")
        } else if binding.param1 != 0 || takes_key[0] {
            format!("{name}:{first}")
        } else {
            name
        }
    }
}

fn ambiguous(name: &str, ids: &[u32]) -> String {
    let ids: Vec<_> = ids.iter().map(|id| format!("#{id}")).collect();
    format!(
        "{name} という名前の動作が複数あります。番号で指定してください: {}",
        ids.join("、")
    )
}

/// One hold-tap, tap dance or mod-morph.
pub struct Entry {
    target: Target,
    state: pb::Behavior,
}

impl Entry {
    fn defined(&self) -> bool {
        self.rules().is_some()
    }

    fn rules(&self) -> Option<&Rules> {
        self.state.rules.as_ref()?.kind.as_ref()
    }

    /// The values by setting name, as text that `set` accepts and as JSON.
    fn values(&self, catalog: &Catalog) -> Vec<(&'static str, String, Json)> {
        let Some(rules) = self.rules() else {
            return Vec::new();
        };
        let text = |text: String| (text.clone(), Json::from(text));
        let ms = |ms: u32| (ms.to_string(), ms.into());
        let optional_ms = |ms: i32| match ms {
            ..0 => ("none".to_owned(), Json::Null),
            _ => (ms.to_string(), ms.into()),
        };
        let flag = |flag: bool| (flag.to_string(), flag.into());
        let mods = |mods: u32| {
            let names = keys::mod_list(mods);
            let text = if names.is_empty() {
                "none".to_owned()
            } else {
                names.join(",")
            };
            (text, names.into())
        };
        let binding = |binding: &Option<pb::Binding>| {
            text(catalog.format_binding(&binding.unwrap_or_default()))
        };
        let mut values = vec![text(self.state.name.clone())];
        match rules {
            Rules::HoldTap(rules) => values.extend([
                ms(rules.tapping_term_ms),
                optional_ms(rules.quick_tap_ms),
                optional_ms(rules.require_prior_idle_ms),
                text(
                    FLAVORS
                        .iter()
                        .find(|(flavor, _)| *flavor == rules.flavor())
                        .map_or("", |(_, name)| *name)
                        .to_owned(),
                ),
                flag(rules.hold_while_undecided),
                flag(rules.hold_while_undecided_linger),
                flag(rules.retro_tap),
                flag(rules.hold_trigger_on_release),
                text(catalog.name(rules.hold_behavior_id)),
                text(catalog.name(rules.tap_behavior_id)),
            ]),
            Rules::ModMorph(rules) => values.extend([
                binding(&rules.normal),
                binding(&rules.morph),
                mods(rules.mods),
                mods(rules.keep_mods),
            ]),
            Rules::TapDance(rules) => {
                let bindings: Vec<_> = rules
                    .bindings
                    .iter()
                    .map(|binding| catalog.format_binding(binding))
                    .collect();
                values.extend([
                    ms(rules.tapping_term_ms),
                    (bindings.join(","), bindings.into()),
                ]);
            }
        }
        self.target
            .kind()
            .settings()
            .iter()
            .zip(values)
            .map(|(key, (text, json))| (*key, text, json))
            .collect()
    }

    pub fn to_json(&self, catalog: &Catalog) -> Json {
        let settings = self.defined().then(|| {
            self.values(catalog)
                .into_iter()
                .map(|(key, _, json)| (key.to_owned(), json))
                .collect::<serde_json::Map<_, _>>()
        });
        json!({
            "target": self.target.to_string(),
            "kind": self.target.kind().name(),
            "customized": self.state.customized,
            "unsaved": self.state.unsaved,
            "settings": settings,
        })
    }

    pub fn to_text(&self, catalog: &Catalog) -> String {
        self.values(catalog)
            .iter()
            .map(|(key, text, _)| format!("{key}={text}\n"))
            .collect()
    }

    pub fn target(&self) -> String {
        self.target.to_string()
    }

    pub fn name(&self) -> &str {
        &self.state.name
    }

    pub fn customized(&self) -> bool {
        self.state.customized
    }

    pub fn unsaved(&self) -> bool {
        self.state.unsaved
    }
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

fn behavior<P: Port>(session: &mut Session<P>, request_type: RequestType) -> Result<pb::Behavior> {
    match request(session, request_type)? {
        ResponseType::Behavior(behavior) => Ok(behavior),
        _ => Err(unexpected()),
    }
}

pub fn list<P: Port>(session: &mut Session<P>) -> Result<pb::ListBehaviorsResponse> {
    match request(
        session,
        RequestType::ListBehaviors(pb::ListBehaviorsRequest {}),
    )? {
        ResponseType::ListBehaviors(list) => Ok(list),
        _ => Err(unexpected()),
    }
}

fn read<P: Port>(
    session: &mut Session<P>,
    behavior_id: u32,
    definition_id: u32,
) -> Result<pb::Behavior> {
    behavior(
        session,
        RequestType::GetBehavior(pb::GetBehaviorRequest {
            behavior_id,
            definition_id,
        }),
    )
}

/// Every hold-tap, and the tap dances and mod-morphs that have a definition.
pub fn all<P: Port>(session: &mut Session<P>, catalog: &Catalog) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for &id in &catalog.list.behavior_ids {
        entries.push(Entry {
            target: Target::HoldTap(catalog.name(id)),
            state: read(session, id, 0)?,
        });
    }
    for kind in [Kind::TapDance, Kind::ModMorph] {
        let Some(set) = catalog.definition_set(kind) else {
            continue;
        };
        for &id in &set.definition_ids {
            entries.push(Entry {
                target: Target::Definition(kind, id),
                state: read(session, set.behavior_id, id)?,
            });
        }
    }
    Ok(entries)
}

/// Also returns a tap dance or mod-morph without a definition.
fn find<P: Port>(session: &mut Session<P>, catalog: &Catalog, target: &Target) -> Result<Entry> {
    let text = match target {
        Target::Definition(kind, id) => {
            let set = catalog.definition_set(*kind).ok_or_else(|| {
                Error::failed(format!(
                    "このファームウェアは {} に対応していません。",
                    kind.name()
                ))
            })?;
            if *id >= set.max_definitions {
                return Err(Error::usage(format!(
                    "{} の番号は 0〜{} で指定してください。",
                    kind.name(),
                    set.max_definitions.saturating_sub(1)
                )));
            }
            return Ok(Entry {
                target: target.clone(),
                state: read(session, set.behavior_id, *id)?,
            });
        }
        Target::HoldTap(text) => text,
    };
    let mut found = Vec::new();
    for &id in &catalog.list.behavior_ids {
        let state = read(session, id, 0)?;
        let device_name = catalog
            .details
            .get(&id)
            .map(|details| details.name.as_str());
        if *text == format!("#{id}") || device_name == Some(text) || state.name == *text {
            found.push(Entry {
                target: Target::HoldTap(catalog.name(id)),
                state,
            });
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(Error::usage(format!(
            "{text} という Hold-Tap はありません。behavior list で確認してください。Tap Dance と Mod-Morph は tap-dance:0 のように番号で指定します。"
        ))),
        _ => Err(Error::usage(ambiguous(
            text,
            &found
                .iter()
                .map(|entry| entry.state.behavior_id)
                .collect::<Vec<_>>(),
        ))),
    }
}

fn undefined(target: &Target) -> Error {
    Error::failed(format!(
        "{target} には定義がありません。作成するには behavior add を使ってください。"
    ))
}

pub fn get<P: Port>(session: &mut Session<P>, catalog: &Catalog, target: &Target) -> Result<Entry> {
    let entry = find(session, catalog, target)?;
    if entry.defined() {
        Ok(entry)
    } else {
        Err(undefined(target))
    }
}

pub enum Change<'a> {
    Add(&'a [Assignment]),
    Set(&'a [Assignment]),
    Reset,
}

/// Changes and stores one behavior, or nothing.
pub fn change<P: Port>(
    session: &mut Session<P>,
    catalog: &Catalog,
    target: &Target,
    change: &Change,
    discard_unsaved: bool,
) -> Result<Entry> {
    if catalog.list.api_version == 0 {
        return Err(Error::failed(
            "このファームウェアでは、CLI からキー動作を変更できません。ファームウェアを更新してください。",
        ));
    }
    let mut entry = find(session, catalog, target)?;
    // Report mistakes before discarding anything.
    let mut apply = plan(catalog, &entry, change)?;
    if entry.state.unsaved && discard_unsaved {
        request(session, RequestType::Discard(pb::DiscardRequest {}))?;
        eprintln!("保存していない変更を破棄しました。");
        entry = find(session, catalog, target)?;
        apply = plan(catalog, &entry, change)?;
    }

    let error = match behavior(session, RequestType::Apply(apply.clone())) {
        Ok(state) => return Ok(Entry { state, ..entry }),
        Err(error) if error.kind == ErrorKind::Timeout => error,
        Err(error) => return Err(error),
    };
    // The device may have stored the behavior and only the response got lost.
    let unknown = || {
        Error::new(
            ErrorKind::Unknown,
            format!(
                "{error} 設定が変わったか確認できませんでした。behavior get で確認してください。"
            ),
        )
    };
    let state = read(session, apply.behavior_id, apply.definition_id).map_err(|_| unknown())?;
    let stored = if apply.reset {
        !state.customized
    } else {
        !state.unsaved
            && apply
                .rules
                .as_ref()
                .is_none_or(|rules| state.rules.as_ref() == Some(rules))
            && apply.name.as_ref().is_none_or(|name| state.name == *name)
    };
    if stored {
        Ok(Entry { state, ..entry })
    } else if state.revision == entry.state.revision {
        Err(Error::failed(format!("{error} 設定は変わっていません。")))
    } else {
        Err(unknown())
    }
}

fn plan(catalog: &Catalog, entry: &Entry, change: &Change) -> Result<pb::ApplyRequest> {
    let mut apply = pb::ApplyRequest {
        behavior_id: entry.state.behavior_id,
        definition_id: entry.state.definition_id,
        expected_revision: Some(entry.state.revision),
        ..Default::default()
    };
    let (assignments, mut rules) = match change {
        Change::Reset | Change::Set(_) if !entry.defined() => return Err(undefined(&entry.target)),
        Change::Reset => {
            apply.reset = true;
            return Ok(apply);
        }
        Change::Add(_) if entry.defined() => {
            return Err(Error::failed(format!(
                "{} は定義済みです。変更するには behavior set を使ってください。",
                entry.target
            )));
        }
        Change::Add(assignments) => (
            assignments,
            match entry.target.kind() {
                Kind::TapDance => Rules::TapDance(pb::TapDance {
                    tapping_term_ms: DEFAULT_TAPPING_TERM_MS,
                    bindings: Vec::new(),
                }),
                _ => Rules::ModMorph(pb::ModMorph::default()),
            },
        ),
        Change::Set(assignments) => (assignments, entry.rules().cloned().ok_or_else(unexpected)?),
    };
    let max_bindings = catalog
        .definition_set(Kind::TapDance)
        .map_or(0, |set| set.max_bindings as usize);
    for Assignment { key, value } in *assignments {
        if key == "name" {
            apply.name = Some(value.clone());
            continue;
        }
        assign(
            catalog,
            &mut rules,
            key,
            value,
            entry.state.fixed_bindings,
            max_bindings,
        )
        .map_err(|reason| Error::usage(format!("{key}: {reason}")))?;
    }
    if assignments
        .iter()
        .any(|assignment| assignment.key != "name")
    {
        apply.rules = Some(pb::Rules { kind: Some(rules) });
    }
    Ok(apply)
}

fn assign(
    catalog: &Catalog,
    rules: &mut Rules,
    key: &str,
    value: &str,
    fixed: bool,
    max_bindings: usize,
) -> Parsed<()> {
    let hold_or_tap = |current: u32| {
        let id = catalog.behavior_id(value)?;
        if fixed && id != current {
            return Err(
                "この Hold-Tap の動作は変更できません。キーマップで指定してください。".to_owned(),
            );
        }
        if catalog.is_runtime(id) {
            return Err(format!("{value} は割り当てられません。"));
        }
        Ok(id)
    };
    match (rules, key) {
        (Rules::HoldTap(rules), "tapping_term_ms") => {
            rules.tapping_term_ms = parse_ms(value, max_term(Kind::HoldTap))?;
        }
        (Rules::HoldTap(rules), "quick_tap_ms") => rules.quick_tap_ms = parse_optional_ms(value)?,
        (Rules::HoldTap(rules), "require_prior_idle_ms") => {
            rules.require_prior_idle_ms = parse_optional_ms(value)?;
        }
        (Rules::HoldTap(rules), "flavor") => rules.set_flavor(parse_flavor(value)?),
        (Rules::HoldTap(rules), "hold_while_undecided") => {
            rules.hold_while_undecided = parse_bool(value)?;
        }
        (Rules::HoldTap(rules), "hold_while_undecided_linger") => {
            rules.hold_while_undecided_linger = parse_bool(value)?;
        }
        (Rules::HoldTap(rules), "retro_tap") => rules.retro_tap = parse_bool(value)?,
        (Rules::HoldTap(rules), "hold_trigger_on_release") => {
            rules.hold_trigger_on_release = parse_bool(value)?;
        }
        (Rules::HoldTap(rules), "hold") => {
            rules.hold_behavior_id = hold_or_tap(rules.hold_behavior_id)?;
        }
        (Rules::HoldTap(rules), "tap") => {
            rules.tap_behavior_id = hold_or_tap(rules.tap_behavior_id)?;
        }
        (Rules::ModMorph(rules), "normal") => rules.normal = Some(catalog.parse_binding(value)?),
        (Rules::ModMorph(rules), "morph") => rules.morph = Some(catalog.parse_binding(value)?),
        (Rules::ModMorph(rules), "mods") => rules.mods = keys::parse_mods(value)?,
        (Rules::ModMorph(rules), "keep_mods") => rules.keep_mods = keys::parse_mods(value)?,
        (Rules::TapDance(rules), "tapping_term_ms") => {
            rules.tapping_term_ms = parse_ms(value, max_term(Kind::TapDance))?;
        }
        (Rules::TapDance(rules), "bindings") => {
            rules.bindings = value
                .split(',')
                .map(|binding| catalog.parse_binding(binding))
                .collect::<Parsed<_>>()?;
            if rules.bindings.len() > max_bindings {
                return Err(format!("割り当ては {max_bindings} 個までです。"));
            }
        }
        _ => return Err("この設定は変更できません。".to_owned()),
    }
    Ok(())
}
