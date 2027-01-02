//! Changes the keyboard to match a file. Every change is checked before the first one is stored.
//! `docs/export-apply-design.md` explains the order and what is left after a failure.

use serde_json::{Value as Json, json};

use crate::behavior::{self, Catalog};
use crate::error::{Error, Kind as ErrorKind, Result, device_error};
use crate::file::{Kind, Line, Mistakes, Section, Target, layer_settings, unused_slots};
use crate::proto::{
    display, pmw3610, runtime_behaviors, runtime_combo, runtime_macro, trackball as trackball_pb,
    virtual_touchpad, zmk::keymap as keymap_pb,
};
use crate::session::{Port, Session};
use crate::{combo, keymap, local, macros, sensor, stdin, trackball};

pub struct Options {
    pub dry_run: bool,
    pub discard_unsaved: bool,
    pub json: bool,
}

/// What to send to the keyboard, with the state that it was planned for.
enum Action {
    Macro(Box<macros::Planned>),
    MacroDefaults(runtime_macro::MacroGlobalSettings, u32),
    Behavior(Box<(behavior::Entry, runtime_behaviors::ApplyRequest)>),
    Combo(Box<(runtime_combo::Combo, runtime_combo::ApplyComboRequest)>),
    ComboDefaults(
        runtime_combo::GlobalSettings,
        runtime_combo::ApplyGlobalSettingsRequest,
    ),
    Keys(u32, Vec<keymap::Change>),
    LayerName(keymap_pb::Layer, String),
    Trackball(Box<trackball_pb::Info>, Vec<trackball::Assignment>),
    Display(Box<local::State<display::Settings>>, display::Settings),
    Touchpad(
        Box<local::State<virtual_touchpad::Settings>>,
        Box<virtual_touchpad::Settings>,
    ),
    Sensor(
        sensor::Sensor,
        Box<pmw3610::SettingsState>,
        pmw3610::SensorSettings,
    ),
}

impl Action {
    /// What the keyboard checks itself comes first, so that a refusal leaves everything alone.
    /// Bindings come after the macros and behaviors that they use.
    fn order(&self, deletes: bool) -> u32 {
        match self {
            Action::Sensor(..) => 0,
            Action::Display(..) => 1,
            Action::Touchpad(..) => 2,
            // `macros::order` has sorted them.
            Action::Macro(_) => 3,
            Action::Behavior(_) => 5 - u32::from(deletes),
            Action::Combo(_) => 7 - u32::from(deletes),
            Action::Keys(..) | Action::LayerName(..) => 8,
            Action::Trackball(..) | Action::MacroDefaults(..) | Action::ComboDefaults(..) => 9,
        }
    }

    fn run<P: Port>(self, session: &mut Session<P>, catalog: Option<&Catalog>) -> Result<()> {
        match self {
            Action::Macro(it) => macros::store(session, &it.before, &it.plan).map(drop),
            Action::MacroDefaults(before, tap_ms) => {
                macros::store_defaults(session, &before, tap_ms).map(drop)
            }
            Action::Behavior(it) => behavior::store(session, it.0, it.1).map(drop),
            Action::Combo(it) => combo::store(session, &it.0, it.1).map(drop),
            Action::ComboDefaults(before, apply) => {
                combo::store_defaults(session, &before, apply).map(drop)
            }
            Action::Keys(layer, changes) => {
                keymap::check_unchanged(session, layer, &changes)?;
                let catalog = catalog.expect("read to plan the keys");
                keymap::store(session, catalog, layer, &changes).map(drop)
            }
            Action::LayerName(before, name) => {
                keymap::check_name_unchanged(session, &before)?;
                keymap::store_name(session, &before, &name).map(drop)
            }
            Action::Trackball(before, values) => {
                trackball::set(session, &before, &values).map(drop)
            }
            Action::Display(before, values) => local::apply(session, &before, &values).map(drop),
            Action::Touchpad(before, values) => local::apply(session, &before, &values).map(drop),
            Action::Sensor(sensor, before, values) => {
                sensor.apply(session, &before, values).map(drop)
            }
        }
    }
}

/// The lines of one setting. Only the steps of a macro have several.
struct Difference {
    key: String,
    before: Vec<String>,
    after: Vec<String>,
}

/// Compares two texts in the form of `get`.
fn differences(before: &str, after: &str) -> Vec<Difference> {
    let mut found: Vec<Difference> = Vec::new();
    for (text, is_after) in [(before, false), (after, true)] {
        for line in text.lines() {
            let (key, value) = line.split_once('=').unwrap_or((line, ""));
            let at = found.iter().position(|it| it.key == key);
            let at = at.unwrap_or_else(|| {
                found.push(Difference {
                    key: key.to_owned(),
                    before: Vec::new(),
                    after: Vec::new(),
                });
                found.len() - 1
            });
            let values = if is_after {
                &mut found[at].after
            } else {
                &mut found[at].before
            };
            values.push(value.to_owned());
        }
    }
    found.retain(|it| it.before != it.after);
    found
}

#[derive(Clone, Copy, PartialEq)]
enum Verb {
    Create,
    Change,
    Delete,
}

struct Step {
    target: Target,
    verb: Verb,
    differences: Vec<Difference>,
    action: Action,
}

impl Step {
    fn title(&self) -> String {
        let verb = match self.verb {
            Verb::Create => " 作成",
            Verb::Change => "",
            Verb::Delete => " 削除",
        };
        // The name of a layer is stored separately from its keys.
        let part = match self.action {
            Action::LayerName(..) => " name",
            _ => "",
        };
        format!("{}{part}{verb}", self.target)
    }

    fn to_text(&self) -> String {
        let mut text = self.title() + "\n";
        for Difference { key, before, after } in &self.differences {
            if let ([before], [after]) = (&before[..], &after[..]) {
                text += &format!("  {key}: {before} → {after}\n");
                continue;
            }
            // Leave out the steps of a macro that stay at the start and at the end.
            let same = |(a, b): &(&String, &String)| a == b;
            let start = before.iter().zip(after).take_while(same).count();
            let (before, after) = (&before[start..], &after[start..]);
            let end = before.iter().rev().zip(after.iter().rev());
            let end = end.take_while(same).count();
            for value in &before[..before.len() - end] {
                text += &format!("  - {key}={value}\n");
            }
            for value in &after[..after.len() - end] {
                text += &format!("  + {key}={value}\n");
            }
        }
        text
    }

    fn to_json(&self) -> Json {
        let values = |key: &str, values: &[String]| match values {
            _ if key == "step" => json!(values),
            [] => Json::Null,
            values => json!(values.join("\n")),
        };
        let changes = self.differences.iter().map(|it| {
            json!({
                "key": it.key,
                "before": values(&it.key, &it.before),
                "after": values(&it.key, &it.after),
            })
        });
        json!({
            "target": self.target.to_string().trim_matches(['[', ']']),
            "action": match self.verb {
                Verb::Create => "create",
                Verb::Change => "change",
                Verb::Delete => "delete",
            },
            "changes": changes.collect::<Vec<_>>(),
        })
    }
}

/// The lines that differ from `current`. A line that `get` prints is fine even if it cannot be
/// read back, such as a behavior that the firmware no longer has.
fn changed(lines: &[Line], current: &str) -> Vec<Line> {
    let current: Vec<_> = current.lines().collect();
    let mut changed = lines.to_vec();
    changed.retain(|line| !current.contains(&line.text.as_str()));
    changed
}

/// Like `changed`, but the steps of a macro only make sense together.
fn changed_steps(lines: &[Line], current: &str) -> Vec<Line> {
    let is_name = |text: &str| text.starts_with("name=");
    let steps = lines.iter().filter(|line| !is_name(&line.text));
    let steps: Vec<_> = steps
        .map(|line| line.text.strip_prefix("step=").unwrap_or(&line.text))
        .collect();
    let now = current.lines().filter(|text| !is_name(text));
    let now: Vec<_> = now.filter_map(|text| text.strip_prefix("step=")).collect();
    let mut changed = lines.to_vec();
    changed.retain(|line| match is_name(&line.text) {
        true => !current.lines().any(|text| text == line.text),
        false => steps != now,
    });
    changed
}

/// Reads the keyboard and plans the changes.
struct Planner<'a> {
    sections: &'a [Section],
    mistakes: Mistakes,
    steps: Vec<Step>,
    /// Targets in the file with unsaved changes.
    unsaved: Vec<Target>,
    catalog: Option<Catalog>,
    keymap: Option<keymap_pb::Keymap>,
}

impl<'a> Planner<'a> {
    fn plan<P: Port>(session: &mut Session<P>, sections: &'a [Section]) -> Result<Self> {
        let mut planner = Self {
            sections,
            mistakes: Mistakes::default(),
            steps: Vec::new(),
            unsaved: Vec::new(),
            catalog: None,
            keymap: None,
        };
        let needs_catalog = |section: &Section| {
            !matches!(
                section.target,
                Target::Trackball | Target::Display | Target::Touchpad | Target::Sensor
            )
        };
        if sections.iter().any(needs_catalog) {
            planner.catalog = Some(Catalog::read(session)?);
            planner.keymap = Some(keymap::read(session)?);
        }
        // Another heading may name the same hold-tap in another way.
        let mut behaviors = Vec::new();
        let mut macros = Vec::new();
        for section in sections {
            let missing = section.target.kind().filter(|it| !it.is_supported(session));
            if missing.is_some() {
                planner.mistakes.add(
                    section,
                    "このファームウェアは対応していません。この見出しを消してください。",
                );
                continue;
            }
            let read = match &section.target {
                Target::Macro(slot) => planner.macro_slot(session, section, *slot, &mut macros),
                Target::MacroDefaults => planner.macro_defaults(session, section),
                Target::Behavior(target) => {
                    planner.behavior(session, section, target, &mut behaviors)
                }
                Target::Combo(slot) => planner.combo(session, section, *slot),
                Target::ComboDefaults => planner.combo_defaults(session, section),
                Target::Keymap(layer) => planner.layer(session, section, *layer),
                Target::Trackball => planner.trackball(session, section),
                Target::Display => planner.local(session, section, |before, values| {
                    Action::Display(Box::new(before), values)
                }),
                Target::Touchpad => planner.local(session, section, |before, values| {
                    Action::Touchpad(Box::new(before), Box::new(values))
                }),
                Target::Sensor => planner.sensor(session, section),
                Target::Unused => planner.unused(session, section, &mut macros),
            };
            match read {
                // Such as a slot that the keyboard does not have.
                Err(error) if error.kind == ErrorKind::Usage => {
                    planner.mistakes.add(section, error);
                }
                read => read?,
            }
        }
        planner.macros(session, macros)?;
        std::mem::take(&mut planner.mistakes).finish()?;
        planner
            .steps
            .sort_by_key(|step| step.action.order(step.verb == Verb::Delete));
        Ok(planner)
    }

    fn catalog(&self) -> &Catalog {
        self.catalog.as_ref().expect("read for these sections")
    }

    fn push(&mut self, target: Target, verb: Verb, before: &str, after: &str, action: Action) {
        let differences = differences(before, after);
        if !differences.is_empty() {
            self.steps.push(Step {
                target,
                verb,
                differences,
                action,
            });
        }
    }

    fn note_unsaved(&mut self, target: &Target, unsaved: bool) {
        if unsaved {
            self.unsaved.push(target.clone());
        }
    }

    fn macro_slot<P: Port>(
        &mut self,
        session: &mut Session<P>,
        section: &Section,
        slot: u32,
        planned: &mut Vec<macros::Planned>,
    ) -> Result<()> {
        use macros::Change;
        let before = macros::find(session, slot)?;
        self.note_unsaved(&section.target, before.unsaved);
        let adding = before.name.is_empty();
        let lines = match adding {
            true => section.lines.clone(),
            false => changed_steps(&section.lines, &macros::to_text(&before, self.catalog())),
        };
        if adding && !self.has_required(section, |it| macros::parse(it, true).map(drop)) {
            return Ok(());
        }
        let catalog = self.catalog.as_ref().expect("read for these sections");
        let plan = self.mistakes.check(section, &lines, |settings| {
            let wanted = macros::parse(settings, false)?;
            let change = match adding {
                true => Change::Add(&wanted),
                false => Change::Set(&wanted),
            };
            macros::plan(catalog, &before, &change)
        });
        if let Some(plan) = plan.filter(|_| !lines.is_empty()) {
            planned.push(macros::Planned { before, plan });
        }
        Ok(())
    }

    /// Checks what the keyboard needs to create something.
    fn has_required(&mut self, section: &Section, check: impl Fn(&[String]) -> Result<()>) -> bool {
        let lines = section.lines.iter().map(|line| line.text.clone());
        let checked = check(&lines.collect::<Vec<_>>());
        if let Err(error) = &checked {
            self.mistakes.add(section, error);
        }
        checked.is_ok()
    }

    /// Adds the steps for the macros, which depend on each other.
    fn macros<P: Port>(
        &mut self,
        session: &mut Session<P>,
        planned: Vec<macros::Planned>,
    ) -> Result<()> {
        if planned.is_empty() {
            return Ok(());
        }
        let settings = macros::defaults(session)?;
        let list = macros::list(session)?;
        match macros::order(&settings, &list, planned) {
            Ok(ordered) => {
                for it in ordered {
                    let text = |detail: &runtime_macro::MacroDetail| match detail.name.len() {
                        0 => String::new(),
                        _ => macros::to_text(detail, self.catalog()),
                    };
                    let (before, after) = (text(&it.before), text(&it.plan.planned(&it.before)));
                    let verb = match (before.is_empty(), after.is_empty()) {
                        (true, _) => Verb::Create,
                        (_, true) => Verb::Delete,
                        _ => Verb::Change,
                    };
                    let target = Target::Macro(it.before.slot);
                    self.push(target, verb, &before, &after, Action::Macro(Box::new(it)));
                }
            }
            Err((slot, reason)) => {
                let section = self
                    .sections
                    .iter()
                    .find(|it| it.target == Target::Macro(slot))
                    .or_else(|| self.sections.iter().find(|it| it.target == Target::Unused));
                let section = section.expect("a section has planned the change");
                self.mistakes.add(section, reason);
            }
        }
        Ok(())
    }

    fn macro_defaults<P: Port>(
        &mut self,
        session: &mut Session<P>,
        section: &Section,
    ) -> Result<()> {
        let before = macros::defaults(session)?;
        macros::require_api(&before)?;
        self.note_unsaved(&section.target, before.unsaved);
        let Some(line) = section.lines.first() else {
            return Ok(());
        };
        let tap_ms = macros::parse_defaults(&[line.text.parse().map_err(Error::usage)?])?;
        let after = runtime_macro::MacroGlobalSettings { tap_ms, ..before };
        self.push(
            section.target.clone(),
            Verb::Change,
            &macros::defaults_text(&before),
            &macros::defaults_text(&after),
            Action::MacroDefaults(before, tap_ms),
        );
        Ok(())
    }

    fn behavior<P: Port>(
        &mut self,
        session: &mut Session<P>,
        section: &Section,
        target: &behavior::Target,
        seen: &mut Vec<(u32, u32)>,
    ) -> Result<()> {
        use behavior::Change;
        behavior::require_api(self.catalog())?;
        let before = behavior::find(session, self.catalog(), target)?;
        if seen.contains(&before.id()) {
            self.mistakes
                .add(section, "同じ動作を指す見出しがほかにもあります。");
            return Ok(());
        }
        seen.push(before.id());
        self.note_unsaved(&section.target, before.unsaved());
        let adding = !before.defined();
        let required = |settings: &[String]| {
            let assignments: Vec<_> = stdin::parse(settings)?;
            behavior::check(target, &assignments, true)
        };
        if adding && !self.has_required(section, required) {
            return Ok(());
        }
        let current = before.to_text(self.catalog());
        let lines = changed(&section.lines, &current);
        let catalog = self.catalog.as_ref().expect("read for these sections");
        let apply = self.mistakes.check(section, &lines, |settings| {
            let assignments: Vec<_> = stdin::parse(settings)?;
            let change = match adding {
                true => Change::Add(&assignments),
                false => Change::Set(&assignments),
            };
            behavior::plan(catalog, &before, &change)
        });
        if let Some(apply) = apply {
            let after = before.planned(&apply).to_text(catalog);
            let verb = if adding { Verb::Create } else { Verb::Change };
            let action = Action::Behavior(Box::new((before, apply)));
            self.push(section.target.clone(), verb, &current, &after, action);
        }
        Ok(())
    }

    fn combo<P: Port>(
        &mut self,
        session: &mut Session<P>,
        section: &Section,
        slot: u32,
    ) -> Result<()> {
        use combo::Change;
        let before = combo::find(session, slot)?;
        self.note_unsaved(&section.target, before.unsaved);
        let adding = combo::unused(&before);
        let required = |settings: &[String]| combo::check(&stdin::parse(settings)?, true);
        if adding && !self.has_required(section, required) {
            return Ok(());
        }
        let current = match adding {
            true => String::new(),
            false => combo::to_text(&before, self.catalog()),
        };
        let lines = changed(&section.lines, &current);
        let catalog = self.catalog.as_ref().expect("read for these sections");
        let layers = self.keymap.iter().flat_map(|keymap| &keymap.layers);
        let keys = layers.map(|layer| layer.bindings.len()).max().unwrap_or(0) as u32;
        let apply = self.mistakes.check(section, &lines, |settings| {
            let assignments: Vec<_> = stdin::parse(settings)?;
            let change = match adding {
                true => Change::Add(&assignments),
                false => Change::Set(&assignments),
            };
            let apply = combo::plan(catalog, &before, &change)?;
            match apply.key_positions.iter().find(|it| **it >= keys) {
                Some(position) => Err(Error::usage(format!(
                    "positions: 位置 {position} はありません。0〜{}で指定してください。",
                    keys.saturating_sub(1)
                ))),
                None => Ok(apply),
            }
        });
        if let Some(apply) = apply {
            let after = combo::to_text(&combo::planned(&before, &apply), catalog);
            let verb = if adding { Verb::Create } else { Verb::Change };
            let action = Action::Combo(Box::new((before, apply)));
            self.push(section.target.clone(), verb, &current, &after, action);
        }
        Ok(())
    }

    fn combo_defaults<P: Port>(
        &mut self,
        session: &mut Session<P>,
        section: &Section,
    ) -> Result<()> {
        let before = combo::defaults(session)?;
        combo::require_api(&before)?;
        self.note_unsaved(&section.target, before.unsaved);
        let current = combo::defaults_text(&before);
        let lines = changed(&section.lines, &current);
        let apply = self.mistakes.check(section, &lines, |settings| {
            combo::plan_defaults(&stdin::parse(settings)?)
        });
        if let Some(apply) = apply {
            let after = combo::defaults_text(&combo::planned_defaults(&before, &apply));
            let action = Action::ComboDefaults(before, apply);
            let target = section.target.clone();
            self.push(target, Verb::Change, &current, &after, action);
        }
        Ok(())
    }

    fn layer<P: Port>(
        &mut self,
        session: &mut Session<P>,
        section: &Section,
        id: u32,
    ) -> Result<()> {
        // It counts for the whole keymap.
        let unsaved = keymap::unsaved(session)?;
        self.note_unsaved(&section.target, unsaved);
        let keymap = self.keymap.as_ref().expect("read for these sections");
        let catalog = self.catalog.as_ref().expect("read for these sections");
        let before = keymap::layer(keymap, id)?.clone();
        let current = keymap::layer_settings_text(&before, catalog)?;
        let lines = changed(&section.lines, &current);
        let planned = self.mistakes.check(section, &lines, |settings| {
            let (name, assignments) = layer_settings(settings)?;
            if let Some(name) = &name {
                keymap::check_name_length(keymap, name)?;
            }
            Ok((name, keymap::plan(catalog, &before, &assignments)?))
        });
        let Some((name, changes)) = planned else {
            return Ok(());
        };
        let target = &section.target;
        let after = keymap::layer_settings_text(&keymap::planned(&before, &changes), catalog)?;
        let action = Action::Keys(id, changes);
        self.push(target.clone(), Verb::Change, &current, &after, action);
        if let Some(name) = name {
            let now = format!("name={}", before.name);
            let wanted = format!("name={name}");
            let action = Action::LayerName(before, name);
            self.push(target.clone(), Verb::Change, &now, &wanted, action);
        }
        Ok(())
    }

    fn trackball<P: Port>(&mut self, session: &mut Session<P>, section: &Section) -> Result<()> {
        let before = trackball::get(session)?;
        self.note_unsaved(&section.target, before.unsaved);
        let current = trackball::to_text(&before, &trackball::Key::ALL);
        let lines = changed(&section.lines, &current);
        // Finds settings that are given twice, even if one of them is the current value.
        let all = self.mistakes.check(section, &section.lines, |settings| {
            trackball::check(&before, &stdin::parse(settings)?)
        });
        let assignments = all.and_then(|()| {
            let parse = |settings: &[String]| stdin::parse::<trackball::Assignment>(settings);
            self.mistakes.check(section, &lines, parse)
        });
        if let Some(assignments) = assignments {
            let after = trackball::planned(&before, &assignments);
            let after = trackball::to_text(&after, &trackball::Key::ALL);
            let action = Action::Trackball(Box::new(before), assignments);
            let target = section.target.clone();
            self.push(target, Verb::Change, &current, &after, action);
        }
        Ok(())
    }

    fn local<S: local::Settings, P: Port>(
        &mut self,
        session: &mut Session<P>,
        section: &Section,
        action: impl Fn(local::State<S>, S) -> Action,
    ) -> Result<()> {
        let before = local::get::<S, P>(session)?;
        self.note_unsaved(&section.target, before.unsaved);
        let keys = local::Key::all();
        let current = local::to_text(&before, &keys);
        let lines = changed(&section.lines, &current);
        let values = self.mistakes.check(section, &lines, |settings| {
            Ok(local::values_of::<S>(&stdin::parse(settings)?))
        });
        if let Some(values) = values {
            let after = local::to_text(&local::planned(&before, &values), &keys);
            let target = section.target.clone();
            self.push(
                target,
                Verb::Change,
                &current,
                &after,
                action(before, values),
            );
        }
        Ok(())
    }

    fn sensor<P: Port>(&mut self, session: &mut Session<P>, section: &Section) -> Result<()> {
        let sensor = sensor::Sensor::find(session)?;
        let before = sensor.get(session)?;
        self.note_unsaved(&section.target, before.unsaved);
        let current = sensor::to_text(&before, &sensor::Key::ALL);
        let lines = changed(&section.lines, &current);
        let parse = |settings: &[String]| stdin::parse::<sensor::Assignment>(settings);
        if let Some(assignments) = self.mistakes.check(section, &lines, parse) {
            let after = sensor::planned(&before, &assignments);
            let after = sensor::to_text(&after, &sensor::Key::ALL);
            let values = sensor::settings_of(&assignments);
            let action = Action::Sensor(sensor, Box::new(before), values);
            let target = section.target.clone();
            self.push(target, Verb::Change, &current, &after, action);
        }
        Ok(())
    }

    /// Deletes what is in the slots, unless the file has a section for it.
    fn unused<P: Port>(
        &mut self,
        session: &mut Session<P>,
        section: &Section,
        macros: &mut Vec<macros::Planned>,
    ) -> Result<()> {
        let sections = self.sections;
        for line in &section.lines {
            for target in unused_slots(std::slice::from_ref(&line.text))? {
                if sections.iter().any(|it| it.target == target) {
                    continue;
                }
                if target.kind().is_some_and(|it| !it.is_supported(session)) {
                    continue;
                }
                let planned = self.delete(session, &target, macros);
                match planned {
                    Err(error) if error.kind == ErrorKind::Usage => {
                        self.mistakes
                            .check(section, std::slice::from_ref(line), |_| {
                                Err::<(), _>(Error::usage(error.to_string()))
                            });
                    }
                    planned => planned?,
                }
            }
        }
        Ok(())
    }

    fn delete<P: Port>(
        &mut self,
        session: &mut Session<P>,
        target: &Target,
        macros: &mut Vec<macros::Planned>,
    ) -> Result<()> {
        let catalog = self.catalog.as_ref().expect("read for these sections");
        match target {
            Target::Macro(slot) => {
                let before = macros::find(session, *slot)?;
                self.note_unsaved(target, before.unsaved);
                if !before.name.is_empty() {
                    let catalog = self.catalog();
                    let plan = macros::plan(catalog, &before, &macros::Change::Delete)?;
                    macros.push(macros::Planned { before, plan });
                }
            }
            Target::Combo(slot) => {
                let before = combo::find(session, *slot)?;
                let text = combo::to_text(&before, catalog);
                self.note_unsaved(target, before.unsaved);
                if !combo::unused(&before) {
                    let apply = combo::plan(self.catalog(), &before, &combo::Change::Delete)?;
                    let action = Action::Combo(Box::new((before, apply)));
                    self.push(target.clone(), Verb::Delete, &text, "", action);
                }
            }
            Target::Behavior(behavior) => {
                behavior::require_api(catalog)?;
                let before = behavior::find(session, catalog, behavior)?;
                let text = before.to_text(catalog);
                self.note_unsaved(target, before.unsaved());
                if before.defined() {
                    let change = behavior::Change::Reset;
                    let apply = behavior::plan(self.catalog(), &before, &change)?;
                    let action = Action::Behavior(Box::new((before, apply)));
                    self.push(target.clone(), Verb::Delete, &text, "", action);
                }
            }
            _ => unreachable!("{target} is not a slot"),
        }
        Ok(())
    }
}

fn discard<P: Port>(session: &mut Session<P>, unsaved: &[Target]) -> Result<()> {
    let mut kinds: Vec<_> = unsaved.iter().filter_map(Target::kind).collect();
    kinds.sort_unstable();
    kinds.dedup();
    for kind in kinds {
        eprint!("{}: ", kind.name());
        match kind {
            Kind::Macro => macros::discard(session)?,
            Kind::Behavior => behavior::discard(session)?,
            Kind::Combo => combo::discard(session)?,
            Kind::Keymap => {
                keymap::discard(session)?;
                eprintln!("保存していない変更を破棄しました。");
            }
            Kind::Trackball => {
                trackball::discard(session)?;
                eprintln!("保存していない変更を破棄しました。");
            }
            Kind::Display => local::discard::<display::Settings, P>(session).map(drop)?,
            Kind::Touchpad => local::discard::<virtual_touchpad::Settings, P>(session).map(drop)?,
            Kind::Sensor => {
                sensor::Sensor::find(session)?.discard(session)?;
            }
        }
    }
    Ok(())
}

fn names<'a>(names: impl Iterator<Item = &'a str>) -> String {
    names.collect::<Vec<_>>().join("、")
}

/// The keyboard has to be unlocked.
pub fn run<P: Port>(
    session: &mut Session<P>,
    sections: &[Section],
    options: &Options,
) -> Result<()> {
    let mut planner = Planner::plan(session, sections)?;
    if !planner.unsaved.is_empty() && options.discard_unsaved && !options.dry_run {
        discard(session, &planner.unsaved)?;
        planner = Planner::plan(session, sections)?;
    }
    let unsaved: Vec<_> = planner.unsaved.iter().map(Target::to_string).collect();
    let unsaved_error = || {
        let error = device_error(trackball_pb::ErrorCode::UnsavedChanges.into(), "");
        let list = names(unsaved.iter().map(String::as_str));
        Error::new(error.kind, format!("{list}: {error}"))
    };

    if options.dry_run {
        print(&planner.steps, options.json);
        if !unsaved.is_empty() && !options.discard_unsaved {
            return Err(unsaved_error());
        }
        if !unsaved.is_empty() {
            eprintln!(
                "注意: 保存していない変更が機器に残っています。表示した差分は、その変更を含む値との違いです。"
            );
        }
        eprintln!("確認だけを行いました。何も変更していません。");
        return Ok(());
    }
    if !unsaved.is_empty() {
        return Err(unsaved_error());
    }
    store(session, planner, options.json)
}

fn print(steps: &[Step], json: bool) {
    if json {
        crate::print_json(&steps.iter().map(Step::to_json).collect());
        return;
    }
    for step in steps {
        print!("{}", step.to_text());
    }
    if steps.is_empty() {
        eprintln!("変更する設定はありません。");
    }
}

/// Stores the changes one by one and stops at the first failure.
fn store<P: Port>(session: &mut Session<P>, planner: Planner, json: bool) -> Result<()> {
    if planner.steps.is_empty() {
        print(&[], json);
        return Ok(());
    }
    let catalog = planner.catalog.as_ref();
    let titles: Vec<_> = planner.steps.iter().map(Step::title).collect();
    let mut report = Vec::new();
    let mut failed = None;
    for (index, step) in planner.steps.into_iter().enumerate() {
        let mut entry = step.to_json();
        let text = step.to_text();
        let status = if failed.is_some() {
            "pending"
        } else if let Err(error) = step.action.run(session, catalog) {
            failed = Some((index, error));
            "failed"
        } else {
            if !json {
                print!("{text}");
            }
            "saved"
        };
        entry["status"] = status.into();
        report.push(entry);
    }
    if json {
        crate::print_json(&report.into());
    }
    let Some((index, error)) = failed else {
        return Ok(());
    };
    let mut message = format!("{}: {error}", titles[index]);
    let list = |titles: &[String]| match titles {
        [] => "なし".to_owned(),
        titles => names(titles.iter().map(String::as_str)),
    };
    message += &format!("\n保存済み: {}", list(&titles[..index]));
    message += &format!("\n未実行: {}", list(&titles[index + 1..]));
    if index > 0 {
        message += "\n同じコマンドをもう一度実行すると、残りの設定を変更します。";
    }
    let kind = match index {
        0 => error.kind,
        _ => ErrorKind::Unknown,
    };
    Err(Error::new(kind, message))
}
