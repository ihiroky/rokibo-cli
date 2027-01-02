//! The file that `export` writes and `apply` reads: the lines of the `get` commands under
//! headings. `docs/export-apply-design.md` explains the format.

use std::collections::BTreeMap;
use std::fmt;
use std::io::Read;

use clap::ValueEnum;

use crate::error::{Error, Kind as ErrorKind, Result};
use crate::proto::{display, virtual_touchpad};
use crate::session::{Port, Session};
use crate::{behavior, combo, keymap, local, macros, sensor, stdin, trackball};

/// Settings that `export` can write on their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum Kind {
    /// マクロと、その共通設定
    Macro,
    /// Hold-Tap、Tap Dance、Mod-Morph
    Behavior,
    /// コンボと、その共通設定
    Combo,
    /// 全レイヤーの割り当てと名前
    Keymap,
    /// ボールの感度とスクロール
    Trackball,
    /// IPS 付きドングルの画面
    Display,
    /// ボールで行うスクロール、ズーム、スワイプ
    Touchpad,
    /// ボールのセンサー
    Sensor,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Macro => "macro",
            Kind::Behavior => "behavior",
            Kind::Combo => "combo",
            Kind::Keymap => "keymap",
            Kind::Trackball => "trackball",
            Kind::Display => "display",
            Kind::Touchpad => "touchpad",
            Kind::Sensor => "sensor",
        }
    }

    /// The subsystem, if the firmware may lack it.
    pub fn subsystem(self) -> Option<&'static str> {
        match self {
            Kind::Macro => Some(macros::SUBSYSTEM),
            Kind::Behavior => Some(behavior::SUBSYSTEM),
            Kind::Combo => Some(combo::SUBSYSTEM),
            Kind::Keymap => None,
            Kind::Trackball => Some(trackball::SUBSYSTEM),
            Kind::Display => Some(<display::Settings as local::Settings>::SUBSYSTEM),
            Kind::Touchpad => Some(<virtual_touchpad::Settings as local::Settings>::SUBSYSTEM),
            Kind::Sensor => Some(sensor::SUBSYSTEM),
        }
    }

    pub fn is_supported<P: Port>(self, session: &Session<P>) -> bool {
        self.subsystem().is_none_or(|name| session.has(name))
    }
}

/// What a heading names.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Macro(u32),
    MacroDefaults,
    Behavior(behavior::Target),
    Combo(u32),
    ComboDefaults,
    Keymap(u32),
    Trackball,
    Display,
    Touchpad,
    Sensor,
    /// The slots to leave empty.
    Unused,
}

impl Target {
    fn parse(title: &str) -> std::result::Result<Self, String> {
        let number = |text: &str| {
            text.parse()
                .map_err(|_| format!("[{title}] の番号を読めません。"))
        };
        if let Some((kind, rest)) = title.split_once(' ') {
            match (kind, rest) {
                ("macro", "defaults") => return Ok(Target::MacroDefaults),
                ("combo", "defaults") => return Ok(Target::ComboDefaults),
                ("macro", slot) => return number(slot).map(Target::Macro),
                ("combo", slot) => return number(slot).map(Target::Combo),
                ("keymap", layer) => return number(layer).map(Target::Keymap),
                ("behavior", target) => return target.parse().map(Target::Behavior),
                _ => {}
            }
        }
        Ok(match title {
            "trackball" => Target::Trackball,
            "display" => Target::Display,
            "touchpad" => Target::Touchpad,
            "sensor" => Target::Sensor,
            "unused" => Target::Unused,
            _ => {
                return Err(format!(
                    "[{title}] という見出しはありません。使える見出し: [macro 番号]、[macro defaults]、[behavior 対象]、[combo 番号]、[combo defaults]、[keymap レイヤー]、[trackball]、[display]、[touchpad]、[sensor]、[unused]"
                ));
            }
        })
    }

    /// `None` for `[unused]`, which covers several.
    pub fn kind(&self) -> Option<Kind> {
        Some(match self {
            Target::Macro(_) | Target::MacroDefaults => Kind::Macro,
            Target::Behavior(_) => Kind::Behavior,
            Target::Combo(_) | Target::ComboDefaults => Kind::Combo,
            Target::Keymap(_) => Kind::Keymap,
            Target::Trackball => Kind::Trackball,
            Target::Display => Kind::Display,
            Target::Touchpad => Kind::Touchpad,
            Target::Sensor => Kind::Sensor,
            Target::Unused => return None,
        })
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Target::Macro(slot) => write!(f, "[macro {slot}]"),
            Target::MacroDefaults => f.write_str("[macro defaults]"),
            Target::Behavior(target) => write!(f, "[behavior {target}]"),
            Target::Combo(slot) => write!(f, "[combo {slot}]"),
            Target::ComboDefaults => f.write_str("[combo defaults]"),
            Target::Keymap(layer) => write!(f, "[keymap {layer}]"),
            Target::Trackball => f.write_str("[trackball]"),
            Target::Display => f.write_str("[display]"),
            Target::Touchpad => f.write_str("[touchpad]"),
            Target::Sensor => f.write_str("[sensor]"),
            Target::Unused => f.write_str("[unused]"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Line {
    number: usize,
    pub text: String,
}

#[derive(Debug)]
pub struct Section {
    number: usize,
    pub target: Target,
    pub lines: Vec<Line>,
}

/// Mistakes with their line numbers, to report all of them at once.
#[derive(Default)]
pub struct Mistakes(Vec<(usize, String)>);

impl Mistakes {
    pub fn add(&mut self, section: &Section, reason: impl fmt::Display) {
        self.0
            .push((section.number, format!("{}: {reason}", section.target)));
    }

    /// Runs `check` on the settings. If it fails, finds the lines that fail on their own.
    pub fn check<T>(
        &mut self,
        section: &Section,
        lines: &[Line],
        check: impl Fn(&[String]) -> Result<T>,
    ) -> Option<T> {
        let settings: Vec<_> = lines.iter().map(|line| line.text.clone()).collect();
        let error = match check(&settings) {
            Ok(checked) => return Some(checked),
            Err(error) => error,
        };
        let known = self.0.len();
        for line in lines {
            if let Err(error) = check(std::slice::from_ref(&line.text)) {
                self.0
                    .push((line.number, format!("{}: {error}", section.target)));
            }
        }
        if self.0.len() == known {
            self.add(section, error);
        }
        None
    }

    pub fn finish(mut self) -> Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        self.0.sort_by_key(|(line, _)| *line);
        let lines = self.0.iter();
        let lines = lines.map(|(line, reason)| format!("\n  {line}行目 {reason}"));
        Err(Error::usage(format!(
            "ファイルに誤りがあります。何も変更していません。{}",
            lines.collect::<String>()
        )))
    }
}

/// The settings of one layer. Its name is not one of the settings of `keymap set`.
pub fn layer_settings(settings: &[String]) -> Result<(Option<String>, Vec<keymap::Assignment>)> {
    let (names, keys): (Vec<_>, Vec<_>) = settings
        .iter()
        .cloned()
        .partition(|text| text.starts_with("name="));
    if names.len() > 1 {
        return Err(Error::usage("name を2回指定しています。"));
    }
    let name = names.first().and_then(|text| text.strip_prefix("name="));
    if let Some(name) = name {
        keymap::check_name(name)?;
    }
    Ok((name.map(str::to_owned), keymap::parse(&keys)?))
}

/// The slots in `[unused]`.
pub fn unused_slots(settings: &[String]) -> Result<Vec<Target>> {
    use behavior::Kind::{ModMorph, TapDance};
    let mut targets = Vec::new();
    for text in settings {
        let (key, slots) = text
            .split_once('=')
            .ok_or_else(|| Error::usage(format!("{text} を combo=1,2 の形で指定してください。")))?;
        for slot in slots.split(',') {
            let slot = slot
                .trim()
                .parse()
                .map_err(|_| Error::usage(format!("{key}: 番号 {slot} を読めません。")))?;
            let target = match key {
                "macro" => Target::Macro(slot),
                "combo" => Target::Combo(slot),
                "tap-dance" => Target::Behavior(behavior::Target::Definition(TapDance, slot)),
                "mod-morph" => Target::Behavior(behavior::Target::Definition(ModMorph, slot)),
                _ => {
                    return Err(Error::usage(format!(
                        "設定 {key} はありません。使える設定: macro、combo、tap-dance、mod-morph"
                    )));
                }
            };
            if targets.contains(&target) {
                return Err(Error::usage(format!("{key} の {slot} が2回あります。")));
            }
            targets.push(target);
        }
    }
    Ok(targets)
}

/// Finds mistakes that do not depend on the keyboard.
fn check(target: &Target, settings: &[String]) -> Result<()> {
    match target {
        Target::Macro(_) => macros::parse(settings, false).map(drop),
        // It has a single setting, which would be missing.
        Target::MacroDefaults if settings.is_empty() => Ok(()),
        Target::MacroDefaults => macros::parse_defaults(&stdin::parse(settings)?).map(drop),
        Target::Behavior(target) => behavior::check(target, &stdin::parse(settings)?, false),
        Target::Combo(_) => combo::check(&stdin::parse(settings)?, false),
        Target::ComboDefaults => combo::check_defaults(&stdin::parse(settings)?),
        Target::Keymap(_) => layer_settings(settings).map(drop),
        Target::Trackball => stdin::parse::<trackball::Assignment>(settings).map(drop),
        Target::Display => local::check::<display::Settings>(&stdin::parse(settings)?),
        Target::Touchpad => local::check::<virtual_touchpad::Settings>(&stdin::parse(settings)?),
        Target::Sensor => sensor::check(&stdin::parse(settings)?),
        Target::Unused => unused_slots(settings).map(drop),
    }
}

/// Reads the file or, for `-`, `input`.
pub fn read(path: &str, mut input: impl Read) -> Result<Vec<Section>> {
    let mut text = String::new();
    let read = if path == "-" {
        input.read_to_string(&mut text).map(drop)
    } else {
        std::fs::read_to_string(path).map(|read| text = read)
    };
    read.map_err(|error| Error::failed(format!("{path} を読み取れませんでした: {error}")))?;
    parse(&text)
}

pub fn parse(text: &str) -> Result<Vec<Section>> {
    let mut mistakes = Mistakes::default();
    let mut sections: Vec<Section> = Vec::new();
    // Settings below a wrong heading are not worth reporting.
    let mut skip = false;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for (number, line) in (1..).zip(text.lines()) {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(title) = line.strip_prefix('[') {
            let target = title
                .trim_end()
                .strip_suffix(']')
                .ok_or_else(|| "見出しの最後に ] がありません。".to_owned())
                .and_then(Target::parse);
            skip = target.is_err();
            match target {
                Err(reason) => mistakes.0.push((number, reason)),
                Ok(target) => {
                    if let Some(first) = sections.iter().find(|it| it.target == target) {
                        let first = first.number;
                        let reason = format!("{target} は{first}行目にもあります。");
                        mistakes.0.push((number, reason));
                    }
                    sections.push(Section {
                        number,
                        target,
                        lines: Vec::new(),
                    });
                }
            }
        } else if skip {
        } else if let Some(section) = sections.last_mut() {
            section.lines.push(Line {
                number,
                text: line.to_owned(),
            });
        } else {
            mistakes.0.push((
                number,
                "設定の前に [combo 0] などの見出しが必要です。".into(),
            ));
            skip = true;
        }
    }
    for section in &sections {
        mistakes.check(section, &section.lines, |settings| {
            check(&section.target, settings)
        });
    }
    mistakes.finish()?;
    if sections.is_empty() {
        return Err(Error::usage("ファイルに設定がありません。"));
    }
    Ok(sections)
}

/// Writes the settings of the keyboard. Notes go to the standard error.
pub fn export<P: Port>(session: &mut Session<P>, kinds: &[Kind]) -> Result<String> {
    let all = kinds.is_empty();
    let mut kinds = if all {
        Kind::value_variants().to_vec()
    } else {
        kinds.to_vec()
    };
    kinds.sort_unstable();
    kinds.dedup();
    let (kinds, missing): (Vec<_>, Vec<_>) =
        kinds.into_iter().partition(|it| it.is_supported(session));
    for kind in missing {
        let message = format!("このファームウェアは {} に対応していません。", kind.name());
        if !all {
            return Err(Error::failed(message));
        }
        eprintln!("注意: {message}");
    }

    let mut writer = Writer::default();
    let needs_catalog = |kind: &Kind| {
        matches!(
            kind,
            Kind::Macro | Kind::Behavior | Kind::Combo | Kind::Keymap
        )
    };
    let catalog = match kinds.iter().any(needs_catalog) {
        true => Some(behavior::Catalog::read(session)?),
        false => None,
    };
    for kind in kinds {
        let unsaved = match (kind, &catalog) {
            (Kind::Macro, Some(catalog)) => writer.macros(session, catalog)?,
            (Kind::Behavior, Some(catalog)) => writer.behaviors(session, catalog)?,
            (Kind::Combo, Some(catalog)) => writer.combos(session, catalog)?,
            (Kind::Keymap, Some(catalog)) => writer.keymap(session, catalog)?,
            (Kind::Trackball, _) => {
                let info = trackball::get(session)?;
                let text = trackball::to_text(&info, &trackball::Key::ALL);
                writer.section(Target::Trackball, &text);
                info.unsaved
            }
            (Kind::Display, _) => {
                let state = local::get::<display::Settings, P>(session)?;
                let text = local::to_text(&state, &local::Key::all());
                writer.section(Target::Display, &text);
                state.unsaved
            }
            (Kind::Touchpad, _) => {
                let state = local::get::<virtual_touchpad::Settings, P>(session)?;
                let text = local::to_text(&state, &local::Key::all());
                writer.section(Target::Touchpad, &text);
                state.unsaved
            }
            (Kind::Sensor, _) => {
                let state = sensor::Sensor::find(session)
                    .and_then(|sensor| sensor.get(session))
                    .map_err(|error| match error.kind {
                        ErrorKind::Failed if all => Error::failed(format!(
                            "{error} センサーを除いて書き出すには、ほかの種類を指定してください: rokibo export macro behavior combo keymap trackball display touchpad"
                        )),
                        _ => error,
                    })?;
                writer.section(Target::Sensor, &sensor::to_text(&state, &sensor::Key::ALL));
                state.unsaved
            }
            (_, None) => unreachable!("the catalog was read for {}", kind.name()),
        };
        if unsaved {
            eprintln!("注意: {} に保存していない変更を含みます。", kind.name());
        }
    }
    let unused: String = writer
        .unused
        .iter()
        .map(|(key, slots)| format!("{key}={}\n", slots.join(",")))
        .collect();
    if !unused.is_empty() {
        writer.section(Target::Unused, &unused);
    }
    // Another client may have stored a name with a line feed, for example.
    parse(&writer.text).map_err(|error| {
        Error::failed(format!(
            "ファイルに書き出せない値があります。Studio などで直してください。{error}"
        ))
    })?;
    Ok(writer.text)
}

#[derive(Default)]
struct Writer {
    text: String,
    unused: BTreeMap<&'static str, Vec<String>>,
}

impl Writer {
    fn section(&mut self, target: Target, settings: &str) {
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        self.text.push_str(&format!("{target}\n{settings}"));
    }

    fn unused(&mut self, key: &'static str, slot: u32) {
        self.unused.entry(key).or_default().push(slot.to_string());
    }

    /// These return whether there are unsaved changes.
    fn macros<P: Port>(
        &mut self,
        session: &mut Session<P>,
        catalog: &behavior::Catalog,
    ) -> Result<bool> {
        let settings = macros::defaults(session)?;
        macros::require_api(&settings)?;
        let mut unsaved = settings.unsaved;
        for slot in 0..settings.max_entries {
            let detail = macros::find(session, slot)?;
            unsaved |= detail.unsaved;
            if detail.name.is_empty() {
                self.unused("macro", slot);
            } else {
                self.section(Target::Macro(slot), &macros::to_text(&detail, catalog));
            }
        }
        self.section(Target::MacroDefaults, &macros::defaults_text(&settings));
        Ok(unsaved)
    }

    fn behaviors<P: Port>(
        &mut self,
        session: &mut Session<P>,
        catalog: &behavior::Catalog,
    ) -> Result<bool> {
        let mut unsaved = false;
        for entry in behavior::all(session, catalog)? {
            unsaved |= entry.unsaved();
            let target = Target::Behavior(entry.target().clone());
            self.section(target, &entry.to_text(catalog));
        }
        for kind in [behavior::Kind::TapDance, behavior::Kind::ModMorph] {
            let Some(set) = catalog.definition_set(kind) else {
                continue;
            };
            for id in (0..set.max_definitions).filter(|id| !set.definition_ids.contains(id)) {
                self.unused(kind.name(), id);
            }
        }
        Ok(unsaved)
    }

    fn combos<P: Port>(
        &mut self,
        session: &mut Session<P>,
        catalog: &behavior::Catalog,
    ) -> Result<bool> {
        let settings = combo::defaults(session)?;
        combo::require_api(&settings)?;
        let mut unsaved = settings.unsaved;
        for slot in 0..settings.max_combo {
            let combo = combo::find(session, slot)?;
            unsaved |= combo.unsaved;
            if combo::unused(&combo) {
                self.unused("combo", slot);
                continue;
            }
            if let Some(problem) = combo::problem(&combo) {
                eprintln!("注意: [combo {slot}] {problem}");
            }
            self.section(Target::Combo(slot), &combo::to_text(&combo, catalog));
        }
        self.section(Target::ComboDefaults, &combo::defaults_text(&settings));
        Ok(unsaved)
    }

    fn keymap<P: Port>(
        &mut self,
        session: &mut Session<P>,
        catalog: &behavior::Catalog,
    ) -> Result<bool> {
        let mut keymap = keymap::read(session)?;
        keymap.layers.sort_by_key(|layer| layer.id);
        for layer in &keymap.layers {
            let text = keymap::layer_settings_text(layer, catalog)?;
            self.section(Target::Keymap(layer.id), &text);
        }
        keymap::unsaved(session)
    }
}
