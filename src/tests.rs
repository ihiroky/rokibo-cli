//! Runs the commands against a simulated keyboard.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read, Write};
use std::time::Duration;

use clap::{CommandFactory, Parser};
use prost::Message;

use crate::behavior::SUBSYSTEM as BEHAVIORS;
use crate::bluetooth::SUBSYSTEM as BLUETOOTH;
use crate::combo::SUBSYSTEM as COMBOS;
use crate::error::Kind;
use crate::local::Settings;
use crate::macros::SUBSYSTEM as MACROS;
use crate::proto::ble_management as bt;
use crate::proto::display as ds;
use crate::proto::pmw3610 as ps;
use crate::proto::runtime_behaviors as rb;
use crate::proto::runtime_combo as cb;
use crate::proto::runtime_macro as mb;
use crate::proto::trackball as pb;
use crate::proto::virtual_touchpad as vt;
use crate::proto::zmk::{behaviors, core, custom, keymap as km, meta, studio};
use crate::sensor::SUBSYSTEM as SENSOR;
use crate::session::{Deframer, Session, frame};
use crate::{Cli, Command, SetArgs};

const TRACKBALL_INDEX: u32 = 7;
const BEHAVIORS_INDEX: u32 = 9;
const SENSOR_INDEX: u32 = 11;
const DISPLAY_INDEX: u32 = 13;
const TOUCHPAD_INDEX: u32 = 15;
const COMBOS_INDEX: u32 = 17;
const MACROS_INDEX: u32 = 19;
const BLUETOOTH_INDEX: u32 = 21;

const KEY_PRESS: u32 = 1;
const LAYER: u32 = 2;
const MOD_TAP: u32 = 3;
const SPARE: u32 = 4;
const TAP_DANCE: u32 = 5;
const MOD_MORPH: u32 = 6;
const STICKY_KEY: u32 = 7;
const TRANSPARENT: u32 = 8;
const MOUSE: u32 = 9;
const PROFILE: u32 = 10;

#[derive(Clone, Copy, PartialEq)]
enum Lost {
    Nothing,
    Request,
    Response,
}

struct Keyboard {
    input: Deframer,
    output: VecDeque<u8>,
    config: pb::Config,
    saved: Option<pb::Config>,
    api_version: u32,
    unsaved: bool,
    locked: bool,
    /// Unlocks after this many lock state requests.
    unlock_after: Option<u32>,
    lost: Lost,
    fail_with: Option<pb::ErrorCode>,
    applied: u32,
    behaviors: Behaviors,
    sensor: Sensor,
    display: Display,
    combos: Combos,
    macros: Macros,
    bluetooth: Bluetooth,
    keymap: Keymap,
    resets: u32,
    /// Stops a reset halfway.
    fail_reset: bool,
    /// The right half keeps its settings in a reset.
    keep_sensor: bool,
}

/// The layers as they work now, and what is stored.
struct Keymap {
    layers: Vec<km::Layer>,
    stored: Vec<km::Layer>,
    /// Layers whose name was ever stored. A discard leaves the name of the others alone.
    named: Vec<u32>,
    unsaved: bool,
    /// The positions set, in order.
    set: Vec<i32>,
    saves: u32,
    /// Refuses this position.
    refuse: Option<i32>,
    /// Fails to save after this many keys.
    save_only: Option<usize>,
    /// Loses a kind of request or its response.
    lost: Option<(&'static str, Lost)>,
    /// Another client stores a key and a name in layer 0 after this many reads.
    change_after: Option<u32>,
}

impl Keymap {
    fn new() -> Self {
        let layers: Vec<_> = (0..7)
            .map(|id| km::Layer {
                id,
                name: format!("L{id}"),
                bindings: vec![
                    km::BehaviorBinding {
                        behavior_id: TRANSPARENT as i32,
                        ..Default::default()
                    };
                    40
                ],
            })
            .collect();
        Self {
            stored: layers.clone(),
            layers,
            named: vec![],
            unsaved: false,
            set: vec![],
            saves: 0,
            refuse: None,
            save_only: None,
            lost: None,
            change_after: None,
        }
    }

    fn discard(&mut self) {
        for (layer, stored) in self.layers.iter_mut().zip(&self.stored) {
            layer.bindings = stored.bindings.clone();
            if self.named.contains(&layer.id) {
                layer.name = stored.name.clone();
            }
        }
        self.unsaved = false;
    }

    /// Stores key by key and stops at the first failure.
    fn save(&mut self) -> bool {
        let mut left = self.save_only.unwrap_or(usize::MAX);
        for (layer, stored) in self.layers.iter().zip(&mut self.stored) {
            for (now, stored) in layer.bindings.iter().zip(&mut stored.bindings) {
                if now != stored {
                    if left == 0 {
                        return false;
                    }
                    left -= 1;
                    *stored = *now;
                }
            }
        }
        if left == 0 {
            return false;
        }
        for (layer, stored) in self.layers.iter().zip(&mut self.stored) {
            if layer.name != stored.name {
                stored.name = layer.name.clone();
                self.named.push(layer.id);
            }
        }
        self.unsaved = false;
        true
    }

    fn answer(&mut self, request: km::request::RequestType) -> Option<km::response::ResponseType> {
        use km::{request::RequestType as Request, response::ResponseType as Response};
        let kind = match &request {
            Request::SetLayerBinding(_) => "set",
            Request::SetLayerProps(_) => "name",
            Request::SaveChanges(_) => "save",
            Request::DiscardChanges(_) => "discard",
            _ => "",
        };
        let lost = self.lost.filter(|(lost, _)| *lost == kind);
        let lost = lost.map_or(Lost::Nothing, |(_, lost)| lost);
        if lost == Lost::Request {
            return None;
        }
        if kind.is_empty() && matches!(request, Request::GetKeymap(_)) {
            self.change_after = match self.change_after {
                Some(0) => {
                    for layers in [&mut self.layers, &mut self.stored] {
                        layers[0].bindings[0].behavior_id = KEY_PRESS as i32;
                        layers[0].name = "Other".into();
                    }
                    None
                }
                left => left.map(|left| left - 1),
            };
        }
        let response = match request {
            Request::GetKeymap(_) => Response::GetKeymap(km::Keymap {
                layers: self.layers.clone(),
                available_layers: 0,
                max_layer_name_length: 20,
            }),
            Request::CheckUnsavedChanges(_) => Response::CheckUnsavedChanges(self.unsaved),
            Request::DiscardChanges(_) => {
                self.discard();
                Response::DiscardChanges(true)
            }
            Request::SetLayerBinding(set) => {
                use km::SetLayerBindingResponse as Code;
                let refused = self.refuse == Some(set.key_position);
                if !refused {
                    self.set.push(set.key_position);
                    self.unsaved = true;
                    self.layers[set.layer_id as usize].bindings[set.key_position as usize] =
                        set.binding.unwrap();
                }
                Response::SetLayerBinding(if refused {
                    Code::SetLayerBindingRespInvalidParameters.into()
                } else {
                    Code::SetLayerBindingRespOk.into()
                })
            }
            Request::SetLayerProps(set) => {
                // Not counted as unsaved.
                self.layers[set.layer_id as usize].name = set.name;
                Response::SetLayerProps(0)
            }
            Request::SaveChanges(_) => {
                use km::save_changes_response::Result as Saved;
                self.saves += 1;
                let saved = if self.save() {
                    Saved::Ok(true)
                } else {
                    Saved::Err(km::SaveChangesErrorCode::SaveChangesErrGeneric.into())
                };
                Response::SaveChanges(km::SaveChangesResponse {
                    result: Some(saved),
                })
            }
            other => panic!("unexpected request {other:?}"),
        };
        (lost != Lost::Response).then_some(response)
    }
}

struct Bluetooth {
    profiles: Vec<bt::ProfileInfo>,
    priority: i32,
    /// The names of the changes received.
    changes: Vec<&'static str>,
}

impl Bluetooth {
    fn new() -> Self {
        let profile = |index| bt::ProfileInfo {
            index,
            address: "00:00:00:00:00:00".into(),
            is_open: true,
            ..Default::default()
        };
        let mut profiles: Vec<_> = (0..5).map(profile).collect();
        profiles[0].is_active = true;
        profiles[1] = bt::ProfileInfo {
            index: 1,
            name: "Laptop".into(),
            address: "C6:05:04:03:02:01".into(),
            is_connected: true,
            ..Default::default()
        };
        Self {
            profiles,
            priority: 0,
            changes: vec![],
        }
    }
}

struct Macros {
    slots: Vec<mb::MacroDetail>,
    saved: Option<Vec<mb::MacroDetail>>,
    staged: Vec<mb::MacroStep>,
    defaults: mb::MacroGlobalSettings,
}

impl Macros {
    fn new() -> Self {
        Self {
            slots: (0..8)
                .map(|slot| mb::MacroDetail {
                    slot,
                    ..Default::default()
                })
                .collect(),
            saved: None,
            staged: vec![],
            defaults: mb::MacroGlobalSettings {
                tap_ms: 30,
                max_entries: 8,
                pool_bytes_total: 1024,
                api_version: 1,
                ..Default::default()
            },
        }
    }
}

struct Combos {
    slots: Vec<cb::Combo>,
    /// What a discard goes back to.
    saved: Option<Vec<cb::Combo>>,
    defaults: cb::GlobalSettings,
}

impl Combos {
    fn new() -> Self {
        Self {
            slots: (0..8)
                .map(|index| cb::Combo {
                    index,
                    ..Default::default()
                })
                .collect(),
            saved: None,
            defaults: cb::GlobalSettings {
                timeout_ms: 50,
                max_combo: 8,
                api_version: 1,
                ..Default::default()
            },
        }
    }

    /// Changes a combo without saving it, as another client would.
    fn stage(&mut self, slot: usize, name: &str) {
        self.saved = Some(self.slots.clone());
        self.slots[slot].name = name.into();
        self.slots[slot].unsaved = true;
        self.slots[slot].revision += 1;
    }
}

/// The display and the touchpad answer the same way, so only the display does more than read.
struct Display {
    /// Older firmware refuses all requests.
    outdated: bool,
    values: ds::Settings,
    staged: Option<ds::Settings>,
    fail_with: Option<ds::ErrorCode>,
}

impl Display {
    fn new() -> Self {
        Self {
            outdated: false,
            values: ds::Settings {
                auto_off_seconds: Some(15),
                logo_ms: Some(3000),
                battery_low: Some(20),
                battery_good: Some(50),
                layout_us: Some(false),
            },
            staged: None,
            fail_with: None,
        }
    }

    fn state(&self) -> ds::SettingsState {
        let values = self.staged.unwrap_or(self.values);
        ds::SettingsState {
            api_version: 1,
            values: Some(values),
            defaults: Some(values),
            unsaved: self.staged.is_some(),
            revision: values.encode_to_vec().iter().fold(17, |sum, byte| {
                sum.wrapping_mul(31u32).wrapping_add((*byte).into())
            }),
        }
    }
}

/// The sensor of the right half.
struct Sensor {
    /// 0 if the computer is connected to the right half, without a dongle.
    source: u32,
    connected: bool,
    api_version: u32,
    values: ps::SensorSettings,
    defaults: ps::SensorSettings,
    staged: Option<ps::SensorSettings>,
    fail_with: Option<ps::ErrorCode>,
    relayed: u32,
    /// Notifications to send after the response.
    answers: Vec<ps::Notification>,
}

impl Sensor {
    fn new() -> Self {
        let defaults = ps::SensorSettings {
            cpi: Some(600),
            report_interval_min_ms: Some(8),
            run_downshift_ms: Some(128),
            rest1_downshift_ms: Some(5000),
            rest2_downshift_ms: Some(17000),
            rest1_sample_ms: Some(40),
            rest2_sample_ms: Some(100),
            rest3_sample_ms: Some(300),
            force_awake: Some(false),
        };
        Self {
            source: 2,
            connected: true,
            api_version: 1,
            values: defaults,
            defaults,
            staged: None,
            fail_with: None,
            relayed: 0,
            answers: vec![],
        }
    }

    fn state(&self) -> ps::SettingsState {
        let values = self.staged.unwrap_or(self.values);
        ps::SettingsState {
            device_index: 0,
            settings_id: "ball".into(),
            values: Some(values),
            defaults: Some(self.defaults),
            unsaved: self.staged.is_some(),
            revision: values.encode_to_vec().iter().fold(17, |sum, byte| {
                sum.wrapping_mul(31u32).wrapping_add((*byte).into())
            }),
        }
    }
}

/// The rules and name by behavior and definition ID.
type Stored = BTreeMap<(u32, u32), (Option<rb::Rules>, String)>;

struct Behaviors {
    /// Display names that differ from the usual ones.
    names: BTreeMap<u32, &'static str>,
    stored: Stored,
    staged: Stored,
    api_version: u32,
}

fn key(param1: u32) -> rb::Binding {
    rb::Binding {
        behavior_id: KEY_PRESS,
        param1,
        param2: 0,
    }
}

fn hold_tap() -> rb::HoldTap {
    rb::HoldTap {
        tapping_term_ms: 200,
        quick_tap_ms: 150,
        require_prior_idle_ms: -1,
        hold_behavior_id: KEY_PRESS,
        tap_behavior_id: KEY_PRESS,
        ..Default::default()
    }
}

impl Behaviors {
    fn state(&self, id: (u32, u32)) -> rb::Behavior {
        let staged = self.staged.get(&id);
        let value = staged.or(self.stored.get(&id));
        let default = [MOD_TAP, SPARE].contains(&id.0).then(|| rb::Rules {
            kind: Some(rb::rules::Kind::HoldTap(hold_tap())),
        });
        let mut state = rb::Behavior {
            behavior_id: id.0,
            definition_id: id.1,
            customized: value.is_some(),
            unsaved: staged.is_some(),
            fixed_bindings: id.0 == MOD_TAP,
            rules: value.and_then(|(rules, _)| rules.clone()).or(default),
            name: value.map_or_else(String::new, |(_, name)| name.clone()),
            revision: 0,
        };
        state.revision = state.encode_to_vec().iter().fold(17, |sum, byte| {
            sum.wrapping_mul(31u32).wrapping_add((*byte).into())
        });
        state
    }

    fn details(&self, id: u32) -> behaviors::GetBehaviorDetailsResponse {
        use behaviors::behavior_parameter_value_description::ValueType;
        let named = |name: &str, value_type| behaviors::BehaviorParameterValueDescription {
            name: name.into(),
            value_type: Some(value_type),
        };
        let parameter = |value_type| named("", value_type);
        let constant = |name, value| named(name, ValueType::Constant(value));
        let range = |max| {
            let range = behaviors::BehaviorParameterValueDescriptionRange { min: 0, max };
            named("ID", ValueType::Range(range))
        };
        let key = || parameter(ValueType::HidUsage(Default::default()));
        let param1 = match id {
            KEY_PRESS | STICKY_KEY | MOD_TAP => vec![key()],
            LAYER => vec![parameter(ValueType::LayerId(Default::default()))],
            TAP_DANCE | MOD_MORPH => vec![range(15)],
            MOUSE => vec![constant("MB1", 1), constant("MB2", 2), constant("a:b", 4)],
            PROFILE => vec![constant("Next Profile", 1), constant("Clear", 0)],
            _ => vec![],
        };
        let name = match id {
            KEY_PRESS => "Key Press",
            LAYER => "Momentary Layer",
            MOD_TAP => "Mod-Tap",
            SPARE => "Runtime Hold-Tap 1",
            TAP_DANCE => "Runtime Tap Dance",
            MOD_MORPH => "Runtime Mod-Morph",
            TRANSPARENT => "Transparent",
            MOUSE => "Mouse Key Press",
            PROFILE => "Bluetooth",
            _ => "Sticky Key",
        };
        behaviors::GetBehaviorDetailsResponse {
            id,
            display_name: (*self.names.get(&id).unwrap_or(&name)).into(),
            metadata: match id {
                PROFILE => vec![
                    behaviors::BehaviorBindingParametersSet {
                        param1,
                        param2: vec![],
                    },
                    behaviors::BehaviorBindingParametersSet {
                        param1: vec![constant("Select Profile", 3)],
                        param2: vec![range(4)],
                    },
                ],
                _ => vec![behaviors::BehaviorBindingParametersSet {
                    param1,
                    param2: if id == MOD_TAP { vec![key()] } else { vec![] },
                }],
            },
        }
    }

    fn defined(&self, behavior_id: u32) -> Vec<u32> {
        let ids = self.stored.keys().filter(|(id, _)| *id == behavior_id);
        ids.map(|(_, definition)| *definition).collect()
    }
}

fn sensor_error(code: ps::ErrorCode) -> Option<ps::response::ResponseType> {
    Some(ps::response::ResponseType::Error(ps::ErrorResponse {
        message: "error".into(),
        code: code.into(),
    }))
}

impl Keyboard {
    /// What the image connected to the computer answers.
    fn sensor(&mut self, request: ps::request::RequestType) -> Option<ps::response::ResponseType> {
        use ps::request::RequestType as Request;
        use ps::response::ResponseType as Response;
        let source = match &request {
            Request::GetInfo(get) => get.source,
            Request::GetSettings(get) => get.source,
            Request::Discard(discard) => discard.source,
            Request::Apply(apply) => apply.source,
            other => panic!("unexpected request {other:?}"),
        };
        let all = source == u32::MAX;
        if self.sensor.source == 0 {
            assert!(source == 0 || all);
            return self.sensor_half(request);
        }
        if !all {
            assert_eq!(source, self.sensor.source);
        }
        if !self.sensor.connected && !all {
            return sensor_error(ps::ErrorCode::PeripheralUnavailable);
        }
        let mut request_id = 0;
        if self.sensor.connected {
            self.sensor.relayed += 1;
            request_id = self.sensor.relayed;
            if let Some(answer) = self.sensor_half(request) {
                // The answer to another client's request comes first.
                self.sensor.answers = [request_id + 100, request_id]
                    .map(|request_id| ps::Notification {
                        notification_type: Some(
                            ps::notification::NotificationType::PeripheralResponse(
                                ps::PeripheralResponse {
                                    source: self.sensor.source,
                                    request_id,
                                    response: Some(ps::Response {
                                        response_type: Some(answer.clone()),
                                    }),
                                },
                            ),
                        ),
                    })
                    .into();
            }
        }
        Some(if all {
            Response::GetInfo(ps::GetInfoResponse {
                devices: vec![],
                relay_request_id: request_id,
                // The dongle has no sensor of its own.
                api_version: 0,
            })
        } else {
            Response::Deferred(ps::DeferredResponse { request_id })
        })
    }

    /// What the half with the sensor answers.
    fn sensor_half(
        &mut self,
        request: ps::request::RequestType,
    ) -> Option<ps::response::ResponseType> {
        use ps::request::RequestType as Request;
        use ps::response::ResponseType as Response;
        match request {
            Request::GetInfo(_) => {
                return Some(Response::GetInfo(ps::GetInfoResponse {
                    devices: vec![ps::DeviceInfo::default()],
                    relay_request_id: 0,
                    api_version: self.sensor.api_version,
                }));
            }
            Request::Discard(_) => self.sensor.staged = None,
            Request::Apply(apply) => {
                let state = self.sensor.state();
                let values = apply.values.unwrap();
                if values.cpi.is_some_and(|cpi| cpi % 200 != 0) {
                    return sensor_error(ps::ErrorCode::InvalidArgument);
                }
                if state.unsaved {
                    return sensor_error(ps::ErrorCode::UnsavedChanges);
                }
                if apply.expected_revision != Some(state.revision) {
                    return sensor_error(ps::ErrorCode::Conflict);
                }
                if let Some(code) = self.sensor.fail_with {
                    return sensor_error(code);
                }
                if self.lost == Lost::Request {
                    return None;
                }
                self.applied += 1;
                let old = &mut self.sensor.values;
                old.cpi = values.cpi.or(old.cpi);
                old.rest1_sample_ms = values.rest1_sample_ms.or(old.rest1_sample_ms);
                old.force_awake = values.force_awake.or(old.force_awake);
                if self.lost == Lost::Response {
                    return None;
                }
            }
            _ => {}
        }
        Some(Response::Settings(self.sensor.state()))
    }

    fn display(&mut self, request: ds::request::RequestType) -> Option<ds::response::ResponseType> {
        use ds::request::RequestType as Request;
        let error = |code: ds::ErrorCode| {
            Some(ds::response::ResponseType::Error(ds::ErrorResponse {
                message: "error".into(),
                code: code.into(),
            }))
        };
        if self.locked && !matches!(request, Request::GetSettings(_)) {
            return error(ds::ErrorCode::Locked);
        }
        match request {
            Request::GetSettings(_) => {}
            Request::Discard(_) => self.display.staged = None,
            Request::Apply(apply) => {
                let state = self.display.state();
                let values = apply.values.unwrap();
                if values.battery_low.is_some_and(|low| low > 50) {
                    return error(ds::ErrorCode::InvalidArgument);
                }
                if state.unsaved {
                    return error(ds::ErrorCode::UnsavedChanges);
                }
                if apply.expected_revision != Some(state.revision) {
                    return error(ds::ErrorCode::Conflict);
                }
                if let Some(code) = self.display.fail_with {
                    return error(code);
                }
                if self.lost == Lost::Request {
                    return None;
                }
                self.applied += 1;
                let old = &mut self.display.values;
                old.auto_off_seconds = values.auto_off_seconds.or(old.auto_off_seconds);
                old.logo_ms = values.logo_ms.or(old.logo_ms);
                old.layout_us = values.layout_us.or(old.layout_us);
                if self.lost == Lost::Response {
                    return None;
                }
            }
        }
        Some(ds::response::ResponseType::Settings(self.display.state()))
    }

    fn new() -> Self {
        let one = Some(pb::Ratio {
            numerator: 1,
            denominator: 1,
        });
        Self {
            input: Deframer::default(),
            output: VecDeque::new(),
            config: pb::Config {
                scroll_layers: 64,
                scroll_tick: 16,
                invert_scroll_x: true,
                pointer_scale: one,
                scroll_scale: one,
            },
            saved: None,
            api_version: 1,
            unsaved: false,
            locked: false,
            unlock_after: None,
            lost: Lost::Nothing,
            fail_with: None,
            applied: 0,
            behaviors: Behaviors {
                names: BTreeMap::new(),
                stored: BTreeMap::new(),
                staged: BTreeMap::new(),
                api_version: 1,
            },
            sensor: Sensor::new(),
            display: Display::new(),
            combos: Combos::new(),
            macros: Macros::new(),
            bluetooth: Bluetooth::new(),
            keymap: Keymap::new(),
            resets: 0,
            fail_reset: false,
            keep_sensor: false,
        }
    }

    /// Changes a value without saving it, as another client would.
    fn stage(&mut self, layers: u32) {
        self.saved = Some(self.config);
        self.config.scroll_layers = layers;
        self.unsaved = true;
    }

    fn discard(&mut self) {
        if let Some(saved) = self.saved.take() {
            self.config = saved;
        }
        self.unsaved = false;
    }

    fn revision(&self) -> u32 {
        self.config.encode_to_vec().iter().fold(17, |sum, byte| {
            sum.wrapping_mul(31u32).wrapping_add((*byte).into())
        })
    }

    fn info(&self) -> pb::response::ResponseType {
        pb::response::ResponseType::Info(pb::Info {
            config: Some(self.config),
            defaults: Some(self.config),
            unsaved: self.unsaved,
            layer_count: 10,
            api_version: self.api_version,
            revision: self.revision(),
        })
    }

    fn apply(&mut self, apply: &pb::ApplyRequest) -> Option<pb::response::ResponseType> {
        let error = |code: pb::ErrorCode| {
            Some(pb::response::ResponseType::Error(pb::ErrorResponse {
                message: "error".into(),
                code: code.into(),
            }))
        };
        if self.locked {
            return error(pb::ErrorCode::Locked);
        }
        if self.unsaved {
            return error(pb::ErrorCode::UnsavedChanges);
        }
        if apply.expected_revision != Some(self.revision()) {
            return error(pb::ErrorCode::Conflict);
        }
        if let Some(code) = self.fail_with {
            return error(code);
        }
        if self.lost == Lost::Request {
            return None;
        }
        self.applied += 1;
        self.config.scroll_layers = apply.scroll_layers.unwrap_or(self.config.scroll_layers);
        self.config.pointer_scale = apply.pointer_scale.or(self.config.pointer_scale);
        self.config.scroll_scale = apply.scroll_scale.or(self.config.scroll_scale);
        (self.lost != Lost::Response).then(|| self.info())
    }

    fn behaviors(
        &mut self,
        request: rb::request::RequestType,
    ) -> Option<rb::response::ResponseType> {
        use rb::request::RequestType as Request;
        use rb::response::ResponseType as Response;
        let error = |code: rb::ErrorCode| {
            Some(Response::Error(rb::ErrorResponse {
                message: "error".into(),
                code: code.into(),
            }))
        };
        let set = |behavior_id, kind: rb::DefinitionKind, max_bindings| rb::DefinitionSet {
            behavior_id,
            kind: kind.into(),
            max_definitions: 16,
            max_bindings,
            definition_ids: self.behaviors.defined(behavior_id),
        };
        let apply = match request {
            Request::ListBehaviors(_) => {
                return Some(Response::ListBehaviors(rb::ListBehaviorsResponse {
                    behavior_ids: vec![MOD_TAP, SPARE],
                    definition_sets: vec![
                        set(MOD_MORPH, rb::DefinitionKind::ModMorph, 0),
                        set(TAP_DANCE, rb::DefinitionKind::TapDance, 5),
                    ],
                    api_version: self.behaviors.api_version,
                }));
            }
            Request::GetBehavior(get) => {
                let id = (get.behavior_id, get.definition_id);
                return Some(Response::Behavior(self.behaviors.state(id)));
            }
            Request::Discard(_) => {
                self.behaviors.staged.clear();
                return Some(Response::Status(rb::StatusResponse {}));
            }
            Request::Apply(apply) => apply,
            other => panic!("unexpected request {other:?}"),
        };
        let id = (apply.behavior_id, apply.definition_id);
        let current = self.behaviors.state(id);
        if self.locked {
            return error(rb::ErrorCode::Locked);
        }
        if current.unsaved {
            return error(rb::ErrorCode::UnsavedChanges);
        }
        if apply.expected_revision != Some(current.revision) {
            return error(rb::ErrorCode::Conflict);
        }
        if self.lost == Lost::Request {
            return None;
        }
        self.applied += 1;
        if apply.reset {
            self.behaviors.stored.remove(&id);
        } else {
            let value = (
                apply.rules.or(current.rules),
                apply.name.unwrap_or(current.name),
            );
            self.behaviors.stored.insert(id, value);
        }
        (self.lost != Lost::Response).then(|| Response::Behavior(self.behaviors.state(id)))
    }

    fn combos(&mut self, request: cb::request::RequestType) -> Option<cb::response::ResponseType> {
        use cb::request::RequestType as Request;
        use cb::response::ResponseType as Response;
        let error = |code: cb::ErrorCode| {
            Some(Response::Error(cb::ErrorResponse {
                message: "error".into(),
                code: code.into(),
            }))
        };
        let combo = |combo: &cb::Combo| {
            Some(Response::GetCombo(cb::GetComboResponse {
                combo: Some(combo.clone()),
            }))
        };
        let settings = |settings: cb::GlobalSettings| {
            Some(Response::GetGlobalSettings(cb::GetGlobalSettingsResponse {
                settings: Some(settings),
            }))
        };
        match request {
            Request::GetGlobalSettings(_) => settings(self.combos.defaults),
            Request::GetCombo(get) => combo(&self.combos.slots[get.index as usize]),
            _ if self.locked => error(cb::ErrorCode::Locked),
            Request::Discard(_) => {
                if let Some(saved) = self.combos.saved.take() {
                    self.combos.slots = saved;
                }
                Some(Response::Status(Default::default()))
            }
            Request::ApplyGlobalSettings(apply) => {
                let old = &mut self.combos.defaults;
                if apply.expected_revision != Some(old.revision) {
                    return error(cb::ErrorCode::Conflict);
                }
                if self.lost == Lost::Request {
                    return None;
                }
                self.applied += 1;
                old.revision += 1;
                old.timeout_ms = apply.timeout_ms.unwrap_or(old.timeout_ms);
                old.slow_release = apply.slow_release.unwrap_or(old.slow_release);
                old.require_prior_idle_ms = apply
                    .require_prior_idle_ms
                    .unwrap_or(old.require_prior_idle_ms);
                let new = *old;
                (self.lost != Lost::Response).then(|| settings(new))?
            }
            Request::ApplyCombo(apply) => {
                let old = &mut self.combos.slots[apply.index as usize];
                // The keyboard of this test has 42 keys.
                if apply.key_positions.iter().any(|position| *position >= 42) {
                    return error(cb::ErrorCode::InvalidArgument);
                }
                if old.unsaved {
                    return error(cb::ErrorCode::UnsavedChanges);
                }
                if apply.expected_revision != Some(old.revision) {
                    return error(cb::ErrorCode::Conflict);
                }
                if self.lost == Lost::Request {
                    return None;
                }
                self.applied += 1;
                let revision = old.revision + 1;
                if apply.reset {
                    *old = cb::Combo {
                        index: apply.index,
                        ..Default::default()
                    };
                } else {
                    if old.key_positions.is_empty() {
                        old.enabled = true;
                    }
                    if !apply.key_positions.is_empty() {
                        old.key_positions = apply.key_positions;
                    }
                    old.set_source(cb::ComboSource::Runtime);
                    old.behavior = apply.behavior.or(old.behavior);
                    old.layer_mask = apply.layer_mask.unwrap_or(old.layer_mask);
                    old.enabled = apply.enabled.unwrap_or(old.enabled);
                    old.timeout_ms = apply.timeout_ms.unwrap_or(old.timeout_ms);
                    old.require_prior_idle_ms = apply
                        .require_prior_idle_ms
                        .unwrap_or(old.require_prior_idle_ms);
                    old.slow_release_override = apply
                        .slow_release_override
                        .unwrap_or(old.slow_release_override);
                    old.name = apply.name.unwrap_or(std::mem::take(&mut old.name));
                }
                old.revision = revision;
                let new = old.clone();
                (self.lost != Lost::Response).then(|| combo(&new))?
            }
            other => panic!("unexpected request {other:?}"),
        }
    }

    fn macros(&mut self, request: mb::request::RequestType) -> Option<mb::response::ResponseType> {
        use mb::request::RequestType as Request;
        use mb::response::ResponseType as Response;
        let error = |code: mb::ErrorCode| {
            Some(Response::Error(mb::ErrorResponse {
                message: "error".into(),
                code: code.into(),
            }))
        };
        let status = |affected_count| {
            Some(Response::Status(mb::StatusResponse {
                affected_count,
                ..Default::default()
            }))
        };
        let settings = |settings| {
            Some(Response::GetMacroGlobalSettings(
                mb::GetMacroGlobalSettingsResponse {
                    settings: Some(settings),
                },
            ))
        };
        let detail = |detail: &mb::MacroDetail| {
            Some(Response::GetMacro(mb::GetMacroResponse {
                r#macro: Some(detail.clone()),
            }))
        };
        match request {
            Request::GetMacroGlobalSettings(_) => settings(self.macros.defaults),
            Request::ListMacros(_) => Some(Response::ListMacros(mb::ListMacrosResponse {
                macros: self
                    .macros
                    .slots
                    .iter()
                    .filter(|it| !it.name.is_empty())
                    .map(|it| mb::MacroSummary {
                        slot: it.slot,
                        name: it.name.clone(),
                        encoded_size: it.encoded_size,
                        has_unsaved_changes: it.unsaved,
                    })
                    .collect(),
                max_macro_bytes: 256,
                max_name_length: 24,
            })),
            _ if self.locked => error(mb::ErrorCode::Locked),
            Request::GetMacro(get) => detail(&self.macros.slots[get.slot as usize]),
            Request::DiscardMacros(_) => {
                if let Some(saved) = self.macros.saved.take() {
                    self.macros.slots = saved;
                }
                status(1)
            }
            Request::StageMacroSteps(stage) => {
                if stage.offset == 0 {
                    self.macros.staged.clear();
                }
                if stage.offset as usize != self.macros.staged.len() {
                    return error(mb::ErrorCode::InvalidArgument);
                }
                self.macros.staged.extend(stage.steps);
                status(self.macros.staged.len() as u32)
            }
            Request::ApplyMacro(apply) => {
                let staged = std::mem::take(&mut self.macros.staged);
                let old = &mut self.macros.slots[apply.slot as usize];
                if apply
                    .staged_step_count
                    .is_some_and(|count| count as usize != staged.len())
                {
                    return error(mb::ErrorCode::InvalidArgument);
                }
                if old.unsaved {
                    return error(mb::ErrorCode::UnsavedChanges);
                }
                if apply.expected_revision != Some(old.revision) {
                    return error(mb::ErrorCode::Conflict);
                }
                if self.lost == Lost::Request {
                    return None;
                }
                self.applied += 1;
                old.revision += 1;
                if apply.remove {
                    old.name.clear();
                    old.steps.clear();
                    old.encoded_size = 0;
                }
                if let Some(name) = apply.name {
                    old.name = name;
                }
                if apply.staged_step_count.is_some() {
                    old.steps = staged;
                    old.encoded_size = 100;
                }
                let new = old.clone();
                (self.lost != Lost::Response).then(|| detail(&new))?
            }
            Request::ApplyMacroGlobalSettings(apply) => {
                let old = &mut self.macros.defaults;
                if apply.expected_revision != Some(old.revision) {
                    return error(mb::ErrorCode::Conflict);
                }
                if self.lost == Lost::Request {
                    return None;
                }
                self.applied += 1;
                old.revision += 1;
                old.tap_ms = apply.tap_ms.unwrap();
                let new = *old;
                (self.lost != Lost::Response).then(|| settings(new))?
            }
            other => panic!("unexpected request {other:?}"),
        }
    }

    fn bluetooth(
        &mut self,
        request: bt::request::RequestType,
    ) -> Option<bt::response::ResponseType> {
        use bt::{request::RequestType, response::ResponseType};
        let ble = &mut self.bluetooth;
        match request {
            RequestType::GetProfiles(_) => {
                return Some(ResponseType::GetProfiles(bt::GetProfilesResponse {
                    profiles: ble.profiles.clone(),
                    max_profiles: 5,
                }));
            }
            RequestType::GetOutputPriority(_) => {
                return Some(ResponseType::GetOutputPriority(
                    bt::GetOutputPriorityResponse {
                        priority: ble.priority,
                    },
                ));
            }
            _ if self.locked => {
                return Some(ResponseType::Error(bt::ErrorResponse {
                    message: "locked".into(),
                    code: bt::ErrorCode::Locked.into(),
                }));
            }
            _ if self.lost == Lost::Request => return None,
            _ => {}
        }
        let success = true;
        let response = match request {
            RequestType::SwitchProfile(request) => {
                ble.changes.push("select");
                for profile in &mut ble.profiles {
                    profile.is_active = profile.index == request.index;
                }
                ResponseType::SwitchProfile(bt::SwitchProfileResponse { success })
            }
            RequestType::SetProfileName(request) => {
                ble.changes.push("rename");
                ble.profiles[request.index as usize].name = request.name;
                ResponseType::SetProfileName(bt::SetProfileNameResponse { success })
            }
            RequestType::UnpairProfile(request) => {
                ble.changes.push("unpair");
                ble.profiles[request.index as usize] = bt::ProfileInfo {
                    index: request.index,
                    is_open: true,
                    ..Default::default()
                };
                ResponseType::UnpairProfile(bt::UnpairProfileResponse { success })
            }
            RequestType::SetOutputPriority(request) => {
                ble.changes.push("output");
                ble.priority = request.priority;
                ResponseType::SetOutputPriority(bt::SetOutputPriorityResponse { success })
            }
            other => panic!("unexpected request {other:?}"),
        };
        (self.lost != Lost::Response).then_some(response)
    }

    fn answer(&mut self, request: studio::Request) -> Option<studio::request_response::Subsystem> {
        use studio::request::Subsystem as Request;
        use studio::request_response::Subsystem as Response;
        match request.subsystem? {
            Request::Core(request) => {
                let response_type = match request.request_type? {
                    core::request::RequestType::GetDeviceInfo(_) => {
                        core::response::ResponseType::GetDeviceInfo(core::GetDeviceInfoResponse {
                            name: "rokibo".into(),
                            serial_number: vec![0xab, 0xac, 0xad],
                        })
                    }
                    core::request::RequestType::GetLockState(_) => {
                        let state = i32::from(!self.locked);
                        if let Some(left) = &mut self.unlock_after {
                            *left = left.saturating_sub(1);
                            self.locked = *left > 0;
                        }
                        core::response::ResponseType::GetLockState(state)
                    }
                    core::request::RequestType::ResetSettings(_) => {
                        if self.locked {
                            return Some(unlock_required());
                        }
                        if self.lost == Lost::Request {
                            return None;
                        }
                        self.resets += 1;
                        if !self.keep_sensor {
                            self.sensor.values = self.sensor.defaults;
                            self.sensor.staged = None;
                        }
                        if self.lost == Lost::Response {
                            return None;
                        }
                        core::response::ResponseType::ResetSettings(!self.fail_reset)
                    }
                    _ => return None,
                };
                Some(Response::Core(core::Response {
                    response_type: Some(response_type),
                }))
            }
            Request::Custom(request) => {
                let response_type = match request.request_type? {
                    custom::request::RequestType::ListCustomSubsystems(_) => {
                        custom::response::ResponseType::ListCustomSubsystems(
                            custom::ListCustomSubsystemResponse {
                                subsystems: [
                                    (TRACKBALL_INDEX, "rokibo__trackball"),
                                    (BEHAVIORS_INDEX, BEHAVIORS),
                                    (SENSOR_INDEX, SENSOR),
                                    (DISPLAY_INDEX, ds::Settings::SUBSYSTEM),
                                    (TOUCHPAD_INDEX, vt::Settings::SUBSYSTEM),
                                    (COMBOS_INDEX, COMBOS),
                                    (MACROS_INDEX, MACROS),
                                    (BLUETOOTH_INDEX, BLUETOOTH),
                                ]
                                .map(|(index, name)| custom::CustomSubsystemInfo {
                                    index,
                                    identifier: name.into(),
                                    ui_url: vec![],
                                })
                                .into(),
                            },
                        )
                    }
                    custom::request::RequestType::Call(call)
                        if call.subsystem_index == BEHAVIORS_INDEX =>
                    {
                        let request = rb::Request::decode(call.payload.as_slice()).unwrap();
                        assert!(call.payload.len() <= 192);
                        let response = rb::Response {
                            response_type: Some(self.behaviors(request.request_type?)?),
                        };
                        custom::response::ResponseType::Call(custom::CallResponse {
                            subsystem_index: BEHAVIORS_INDEX,
                            payload: response.encode_to_vec(),
                        })
                    }
                    custom::request::RequestType::Call(call)
                        if call.subsystem_index == COMBOS_INDEX =>
                    {
                        let request = cb::Request::decode(call.payload.as_slice()).unwrap();
                        assert!(call.payload.len() <= 192);
                        let response = cb::Response {
                            response_type: Some(self.combos(request.request_type?)?),
                        };
                        custom::response::ResponseType::Call(custom::CallResponse {
                            subsystem_index: COMBOS_INDEX,
                            payload: response.encode_to_vec(),
                        })
                    }
                    custom::request::RequestType::Call(call)
                        if call.subsystem_index == MACROS_INDEX =>
                    {
                        let request = mb::Request::decode(call.payload.as_slice()).unwrap();
                        assert!(call.payload.len() <= 192);
                        let response = mb::Response {
                            response_type: Some(self.macros(request.request_type?)?),
                        };
                        custom::response::ResponseType::Call(custom::CallResponse {
                            subsystem_index: MACROS_INDEX,
                            payload: response.encode_to_vec(),
                        })
                    }
                    custom::request::RequestType::Call(call)
                        if call.subsystem_index == BLUETOOTH_INDEX =>
                    {
                        let request = bt::Request::decode(call.payload.as_slice()).unwrap();
                        let response = bt::Response {
                            response_type: Some(self.bluetooth(request.request_type?)?),
                        };
                        custom::response::ResponseType::Call(custom::CallResponse {
                            subsystem_index: BLUETOOTH_INDEX,
                            payload: response.encode_to_vec(),
                        })
                    }
                    custom::request::RequestType::Call(call)
                        if call.subsystem_index == SENSOR_INDEX =>
                    {
                        if self.locked {
                            return Some(unlock_required());
                        }
                        let request = ps::Request::decode(call.payload.as_slice()).unwrap();
                        let response = ps::Response {
                            response_type: Some(self.sensor(request.request_type?)?),
                        };
                        custom::response::ResponseType::Call(custom::CallResponse {
                            subsystem_index: SENSOR_INDEX,
                            payload: response.encode_to_vec(),
                        })
                    }
                    custom::request::RequestType::Call(call)
                        if matches!(call.subsystem_index, DISPLAY_INDEX | TOUCHPAD_INDEX) =>
                    {
                        if self.display.outdated {
                            return Some(simple_error(meta::ErrorConditions::Generic));
                        }
                        let payload = if call.subsystem_index == DISPLAY_INDEX {
                            let request = ds::Request::decode(call.payload.as_slice()).unwrap();
                            let response_type = Some(self.display(request.request_type?)?);
                            ds::Response { response_type }.encode_to_vec()
                        } else {
                            let request = vt::Request::decode(call.payload.as_slice()).unwrap();
                            assert!(matches!(
                                request.request_type?,
                                vt::request::RequestType::GetSettings(_)
                            ));
                            let state = vt::SettingsState {
                                api_version: 1,
                                ..Default::default()
                            };
                            let response_type = Some(vt::response::ResponseType::Settings(state));
                            vt::Response { response_type }.encode_to_vec()
                        };
                        custom::response::ResponseType::Call(custom::CallResponse {
                            subsystem_index: call.subsystem_index,
                            payload,
                        })
                    }
                    custom::request::RequestType::Call(call) => {
                        assert_eq!(call.subsystem_index, TRACKBALL_INDEX);
                        let request = pb::Request::decode(call.payload.as_slice()).unwrap();
                        let response_type = match request.request_type? {
                            pb::request::RequestType::GetInfo(_) => self.info(),
                            pb::request::RequestType::Discard(_) => {
                                self.discard();
                                self.info()
                            }
                            pb::request::RequestType::Apply(apply) => self.apply(&apply)?,
                            other => panic!("unexpected request {other:?}"),
                        };
                        custom::response::ResponseType::Call(custom::CallResponse {
                            subsystem_index: TRACKBALL_INDEX,
                            payload: pb::Response {
                                response_type: Some(response_type),
                            }
                            .encode_to_vec(),
                        })
                    }
                };
                Some(Response::Custom(custom::Response {
                    response_type: Some(response_type),
                }))
            }
            Request::Behaviors(request) if !self.locked => {
                use behaviors::{request::RequestType, response::ResponseType};
                let response_type = match request.request_type? {
                    RequestType::ListAllBehaviors(_) => {
                        ResponseType::ListAllBehaviors(behaviors::ListAllBehaviorsResponse {
                            behaviors: (KEY_PRESS..=PROFILE).collect(),
                        })
                    }
                    RequestType::GetBehaviorDetails(get) => {
                        ResponseType::GetBehaviorDetails(self.behaviors.details(get.behavior_id))
                    }
                };
                Some(Response::Behaviors(behaviors::Response {
                    response_type: Some(response_type),
                }))
            }
            Request::Keymap(request) if !self.locked => Some(Response::Keymap(km::Response {
                response_type: Some(self.keymap.answer(request.request_type?)?),
            })),
            _ => Some(unlock_required()),
        }
    }

    fn send(&mut self, message: studio::response::Type) {
        let message = studio::Response {
            r#type: Some(message),
        };
        self.output.extend(frame(&message.encode_to_vec()));
    }
}

fn unlock_required() -> studio::request_response::Subsystem {
    simple_error(meta::ErrorConditions::UnlockRequired)
}

fn simple_error(condition: meta::ErrorConditions) -> studio::request_response::Subsystem {
    studio::request_response::Subsystem::Meta(meta::Response {
        response_type: Some(meta::response::ResponseType::SimpleError(condition.into())),
    })
}

impl Write for &mut Keyboard {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for &byte in bytes {
            let Some(payload) = self.input.push(byte) else {
                continue;
            };
            let size = frame(&payload).len();
            assert!(size <= 192, "{size} bytes overflow the receive buffer");
            let request = studio::Request::decode(payload.as_slice()).unwrap();
            let request_id = request.request_id;
            let Some(subsystem) = self.answer(request) else {
                continue;
            };
            // A late answer and a notification come before the real one.
            self.send(studio::response::Type::RequestResponse(
                studio::RequestResponse {
                    request_id: request_id.wrapping_sub(1),
                    subsystem: None,
                },
            ));
            self.send(studio::response::Type::Notification(
                studio::Notification::default(),
            ));
            self.send(studio::response::Type::RequestResponse(
                studio::RequestResponse {
                    request_id,
                    subsystem: Some(subsystem),
                },
            ));
            for answer in std::mem::take(&mut self.sensor.answers) {
                let notification = custom::CustomNotification {
                    subsystem_index: SENSOR_INDEX,
                    payload: answer.encode_to_vec(),
                };
                self.send(studio::response::Type::Notification(studio::Notification {
                    subsystem: Some(studio::notification::Subsystem::Custom(
                        custom::Notification {
                            notification_type: Some(
                                custom::notification::NotificationType::CustomNotification(
                                    notification,
                                ),
                            ),
                        },
                    )),
                }));
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for &mut Keyboard {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.output.is_empty() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // Small chunks split frames.
        let size = buffer.len().min(5).min(self.output.len());
        for slot in &mut buffer[..size] {
            *slot = self.output.pop_front().unwrap();
        }
        Ok(size)
    }
}

fn set_args(args: &[&str]) -> SetArgs {
    let args = [&["rokibo", "set"], args].concat();
    match Cli::try_parse_from(args).unwrap().command {
        Command::Set(args) => args,
        _ => unreachable!(),
    }
}

fn set(keyboard: &mut Keyboard, args: &[&str]) -> Result<(), Kind> {
    let mut session = Session::open(keyboard).unwrap();
    session.timeout = Duration::from_millis(30);
    crate::set(&mut session, &set_args(args), false).map_err(|error| error.kind)
}

fn ratio(numerator: u32, denominator: u32) -> Option<pb::Ratio> {
    Some(pb::Ratio {
        numerator,
        denominator,
    })
}

#[test]
fn arguments_are_consistent() {
    Cli::command().debug_assert();
    for bad in [
        "trackball.sensitivity",
        "trackball.cpi=1",
        "trackball.sensitivity=0",
    ] {
        assert!(
            Cli::try_parse_from(["rokibo", "set", bad]).is_err(),
            "{bad}"
        );
    }
    assert!(Cli::try_parse_from(["rokibo", "set"]).is_err());
    assert_eq!(
        set_args(&["trackball.sensitivity=1"]).unlock.wait_unlock,
        None
    );
    assert_eq!(
        set_args(&["--wait-unlock", "trackball.sensitivity=1"])
            .unlock
            .wait_unlock,
        Some(60)
    );
    assert_eq!(
        set_args(&["--wait-unlock=5", "trackball.sensitivity=1"])
            .unlock
            .wait_unlock,
        Some(5)
    );
}

#[test]
fn reads_the_device() {
    let mut keyboard = Keyboard::new();
    let mut session = Session::open(&mut keyboard).unwrap();
    assert_eq!(session.device_name().unwrap(), "rokibo");
    assert!(!session.locked().unwrap());
    assert_eq!(
        session.subsystems(),
        [
            SENSOR,
            COMBOS,
            MACROS,
            BLUETOOTH,
            BEHAVIORS,
            vt::Settings::SUBSYSTEM,
            ds::Settings::SUBSYSTEM,
            "rokibo__trackball"
        ]
    );
    crate::info(&mut session, "test", true).unwrap();
    crate::get(&mut session, &[], false).unwrap();
}

#[test]
fn prints_json_with_matching_types() {
    let mut keyboard = Keyboard::new();
    keyboard.config.pointer_scale = ratio(3, 2);
    keyboard.config.scroll_layers = 0b110_0000;
    let mut session = Session::open(&mut keyboard).unwrap();
    let info = crate::trackball::get(&mut session).unwrap();
    assert_eq!(
        crate::settings_json(&info, &crate::Key::ALL),
        serde_json::json!({
            "trackball.sensitivity": 1.5,
            "trackball.scroll_scale": 1,
            "trackball.scroll_layers": [5, 6],
        })
    );
    let json = |numerator, denominator| {
        crate::trackball::Value::Ratio(pb::Ratio {
            numerator,
            denominator,
        })
        .to_json()
    };
    assert_eq!(json(1, 3).as_f64(), Some(1.0 / 3.0));
    assert_eq!(
        crate::trackball::Value::Layers(0).to_json(),
        serde_json::json!([])
    );
}

#[test]
fn sets_only_the_given_values() {
    let mut keyboard = Keyboard::new();
    set(
        &mut keyboard,
        &["trackball.sensitivity=1.5", "trackball.scroll_layers=none"],
    )
    .unwrap();
    assert_eq!(keyboard.config.pointer_scale, ratio(3, 2));
    assert_eq!(keyboard.config.scroll_scale, ratio(1, 1));
    assert_eq!(keyboard.config.scroll_layers, 0);
    assert_eq!(keyboard.applied, 1);
}

#[test]
fn checks_values_before_sending_them() {
    let mut keyboard = Keyboard::new();
    keyboard.locked = true;
    for args in [
        &["trackball.scroll_layers=10"][..],
        &["trackball.sensitivity=1", "trackball.sensitivity=2"],
    ] {
        assert_eq!(set(&mut keyboard, args), Err(Kind::Usage));
    }
    keyboard.config.pointer_scale = None;
    assert_eq!(
        set(&mut keyboard, &["trackball.sensitivity=2"]),
        Err(Kind::Failed)
    );
    keyboard.api_version = 0;
    assert_eq!(
        set(&mut keyboard, &["trackball.scroll_layers=1"]),
        Err(Kind::Failed)
    );
    let mut session = Session::open(&mut keyboard).unwrap();
    crate::get(&mut session, &[], false).unwrap();
    assert!(crate::get(&mut session, &[crate::Key::Sensitivity], false).is_err());
}

#[test]
fn reports_a_locked_keyboard_or_waits() {
    let mut keyboard = Keyboard::new();
    keyboard.locked = true;
    let value = "trackball.sensitivity=2";
    assert_eq!(set(&mut keyboard, &[value]), Err(Kind::Locked));
    assert_eq!(
        set(&mut keyboard, &["--wait-unlock=0", value]),
        Err(Kind::Locked)
    );
    keyboard.unlock_after = Some(2);
    assert_eq!(set(&mut keyboard, &["--wait-unlock=5", value]), Ok(()));
    assert_eq!(keyboard.config.pointer_scale, ratio(2, 1));
}

#[test]
fn maps_device_errors_to_exit_codes() {
    let value = "trackball.sensitivity=2";
    for (code, kind) in [
        (pb::ErrorCode::Conflict, Kind::Conflict),
        (pb::ErrorCode::StorageFailed, Kind::Failed),
        (pb::ErrorCode::StateUnknown, Kind::Unknown),
    ] {
        let mut keyboard = Keyboard::new();
        keyboard.fail_with = Some(code);
        assert_eq!(set(&mut keyboard, &[value]), Err(kind));
    }
    let mut keyboard = Keyboard::new();
    keyboard.unsaved = true;
    assert_eq!(set(&mut keyboard, &[value]), Err(Kind::Conflict));
}

#[test]
fn checks_the_settings_when_the_response_is_lost() {
    let value = "trackball.sensitivity=2";
    let mut keyboard = Keyboard::new();
    keyboard.lost = Lost::Response;
    assert_eq!(set(&mut keyboard, &[value]), Ok(()));
    assert_eq!(keyboard.applied, 1, "the request is not repeated");

    let mut keyboard = Keyboard::new();
    keyboard.lost = Lost::Request;
    assert_eq!(set(&mut keyboard, &[value]), Err(Kind::Failed));
}

#[test]
fn discards_unsaved_changes_only_when_told_to() {
    let value = "trackball.sensitivity=2";
    let mut keyboard = Keyboard::new();
    keyboard.stage(1);
    assert_eq!(set(&mut keyboard, &[value]), Err(Kind::Conflict));
    assert_eq!(keyboard.config.scroll_layers, 1);
    let refused = "trackball.scroll_layers=31";
    assert!(set(&mut keyboard, &["--discard-unsaved", refused]).is_err());
    assert!(keyboard.unsaved);
    assert_eq!(set(&mut keyboard, &["--discard-unsaved", value]), Ok(()));
    assert_eq!(keyboard.config.scroll_layers, 64);
    assert_eq!(keyboard.config.pointer_scale, ratio(2, 1));
}

fn behavior(keyboard: &mut Keyboard, args: &[&str]) -> Result<(), Kind> {
    let args = [&["rokibo", "behavior"], args].concat();
    let Ok(cli) = Cli::try_parse_from(args) else {
        return Err(Kind::Usage);
    };
    let Command::Behavior(command) = cli.command else {
        unreachable!()
    };
    let mut session = Session::open(keyboard).unwrap();
    session.timeout = Duration::from_millis(30);
    crate::behavior(&mut session, &command, false).map_err(|error| error.kind)
}

/// What `behavior get` prints.
fn printed(keyboard: &mut Keyboard, target: &str) -> String {
    let mut session = Session::open(keyboard).unwrap();
    let catalog = crate::behavior::Catalog::read(&mut session).unwrap();
    let target = target.parse().unwrap();
    crate::behavior::get(&mut session, &catalog, &target)
        .unwrap()
        .to_text(&catalog)
}

fn json(keyboard: &mut Keyboard, target: &str) -> serde_json::Value {
    let mut session = Session::open(keyboard).unwrap();
    let catalog = crate::behavior::Catalog::read(&mut session).unwrap();
    let target = target.parse().unwrap();
    crate::behavior::get(&mut session, &catalog, &target)
        .unwrap()
        .to_json(&catalog)
}

#[test]
fn creates_changes_and_deletes_a_tap_dance() {
    let mut keyboard = Keyboard::new();
    let target = "tap-dance:3";
    let bindings = "bindings=key:ESC,key:LSHFT+N2,Momentary Layer:1,Sticky Key:LSHFT";
    assert_eq!(
        behavior(&mut keyboard, &["set", target, bindings]),
        Err(Kind::Failed)
    );
    behavior(&mut keyboard, &["add", target, bindings, "name=Esc/2"]).unwrap();
    assert_eq!(
        printed(&mut keyboard, target),
        "name=Esc/2\ntapping_term_ms=200\n\
         bindings=key:ESC,key:LSHFT+N2,Momentary Layer:1,Sticky Key:LSHFT\n"
    );
    assert_eq!(
        behavior(&mut keyboard, &["add", target, bindings]),
        Err(Kind::Failed),
        "add does not overwrite"
    );

    behavior(&mut keyboard, &["set", target, "tapping_term_ms=250"]).unwrap();
    let value = json(&mut keyboard, target);
    assert_eq!(value["settings"]["tapping_term_ms"], 250);
    assert_eq!(value["settings"]["name"], "Esc/2");
    assert_eq!(value["settings"]["bindings"][1], "key:LSHFT+N2");
    assert_eq!(keyboard.applied, 2);

    behavior(&mut keyboard, &["list"]).unwrap();
    behavior(&mut keyboard, &["reset", target]).unwrap();
    assert!(keyboard.behaviors.stored.is_empty());
    for command in ["get", "reset"] {
        assert_eq!(
            behavior(&mut keyboard, &[command, target]),
            Err(Kind::Failed)
        );
    }
}

#[test]
fn creates_the_largest_behavior_and_a_mod_morph() {
    let mut keyboard = Keyboard::new();
    let name = format!("name={}", "a".repeat(32));
    let largest = format!("bindings={}", ["key:0xff07ffff"; 5].join(","));
    behavior(&mut keyboard, &["add", "tap-dance:15", &name, &largest]).unwrap();
    let more = format!("{largest},key:A");
    assert_eq!(
        behavior(&mut keyboard, &["set", "tap-dance:15", &more]),
        Err(Kind::Usage)
    );

    let morph = ["normal=key:BSPC", "morph=key:DEL", "mods=LSHFT,RSHFT"];
    behavior(
        &mut keyboard,
        &[&["add", "mod-morph:0"], &morph[..]].concat(),
    )
    .unwrap();
    assert_eq!(
        keyboard.behaviors.state((MOD_MORPH, 0)).rules.unwrap().kind,
        Some(rb::rules::Kind::ModMorph(rb::ModMorph {
            normal: Some(key(0x7002a)),
            morph: Some(key(0x7004c)),
            mods: 0x22,
            keep_mods: 0,
        }))
    );
    let value = json(&mut keyboard, "mod-morph:0");
    assert_eq!(
        value["settings"]["mods"],
        serde_json::json!(["LSHFT", "RSHFT"])
    );
}

#[test]
fn changes_and_resets_a_hold_tap() {
    let mut keyboard = Keyboard::new();
    let args = ["flavor=balanced", "quick_tap_ms=none", "retro_tap=true"];
    behavior(&mut keyboard, &[&["set", "Mod-Tap"], &args[..]].concat()).unwrap();
    let expected = rb::HoldTap {
        flavor: rb::Flavor::Balanced.into(),
        quick_tap_ms: -1,
        retro_tap: true,
        ..hold_tap()
    };
    assert_eq!(
        keyboard.behaviors.state((MOD_TAP, 0)).rules.unwrap().kind,
        Some(rb::rules::Kind::HoldTap(expected))
    );
    let value = json(&mut keyboard, "Mod-Tap");
    assert_eq!(value["settings"]["quick_tap_ms"], serde_json::Value::Null);
    assert_eq!(value["settings"]["retro_tap"], true);
    assert_eq!(value["settings"]["hold"], "Key Press");

    // The output of get is valid input for set.
    for target in ["Mod-Tap", "Runtime Hold-Tap 1"] {
        let before = printed(&mut keyboard, target);
        let args: Vec<_> = ["set", target].into_iter().chain(before.lines()).collect();
        behavior(&mut keyboard, &args).unwrap();
        assert_eq!(printed(&mut keyboard, target), before);
    }

    assert_eq!(
        behavior(&mut keyboard, &["set", "Mod-Tap", "hold=Momentary Layer"]),
        Err(Kind::Usage),
        "its behaviors are fixed"
    );
    behavior(
        &mut keyboard,
        &[
            "set",
            "Runtime Hold-Tap 1",
            "hold=Momentary Layer",
            "name=Thumb",
        ],
    )
    .unwrap();
    assert!(printed(&mut keyboard, "Thumb").contains("hold=Momentary Layer\n"));
    assert_eq!(
        printed(&mut keyboard, "#4"),
        printed(&mut keyboard, "Thumb")
    );
    behavior(&mut keyboard, &["reset", "Thumb"]).unwrap();
    behavior(&mut keyboard, &["reset", "Mod-Tap"]).unwrap();
    assert!(keyboard.behaviors.stored.is_empty());
}

#[test]
fn refuses_wrong_behavior_arguments_before_unlocking() {
    let mut keyboard = Keyboard::new();
    keyboard.locked = true;
    let long = format!("name={}", "あ".repeat(11));
    for args in [
        &["set", "Mod-Tap", "bindings=key:A"][..],
        &["set", "Mod-Tap", "flavor=fast"],
        &["set", "Mod-Tap", "tapping_term_ms=32768"],
        &["set", "Mod-Tap", "quick_tap_ms=-1"],
        &["set", "Mod-Tap", "retro_tap=1"],
        &["set", "Mod-Tap", "retro_tap=true", "retro_tap=true"],
        &["set", "Mod-Tap", &long],
        &["set", "Mod-Tap", "name=a\nb"],
        &["set", "Mod-Tap"],
        &["set", "tap-dance:x", "name=a"],
        &["add", "Mod-Tap", "name=a"],
        &["add", "tap-dance:0", "name=a"],
        &["add", "mod-morph:0", "normal=key:A", "morph=key:B"],
        &[
            "add",
            "mod-morph:0",
            "normal=key:A",
            "morph=key:B",
            "mods=A",
        ],
    ] {
        assert_eq!(behavior(&mut keyboard, args), Err(Kind::Usage), "{args:?}");
    }
    for args in [&["list"][..], &["get", "Mod-Tap"], &["reset", "Mod-Tap"]] {
        assert_eq!(behavior(&mut keyboard, args), Err(Kind::Locked), "{args:?}");
    }
    keyboard.unlock_after = Some(2);
    behavior(&mut keyboard, &["list", "--wait-unlock=5"]).unwrap();
}

#[test]
fn refuses_behaviors_the_keyboard_does_not_have() {
    let mut keyboard = Keyboard::new();
    for args in [
        &["get", "Nope"][..],
        &["get", "#1"],
        &["get", "tap-dance:16"],
        &["add", "tap-dance:0", "bindings=key:NOPE"],
        &["add", "tap-dance:0", "bindings=Nope:1"],
        &["add", "tap-dance:0", "bindings=Key Press"],
        &["add", "tap-dance:0", "bindings=key:A:1:2"],
        &["add", "tap-dance:0", "bindings=Momentary Layer:A"],
        &["add", "tap-dance:0", "bindings=Mod-Tap:1"],
        &["add", "tap-dance:0", "bindings="],
        &["set", "Runtime Hold-Tap 1", "tap=Mod-Tap"],
    ] {
        assert_eq!(behavior(&mut keyboard, args), Err(Kind::Usage), "{args:?}");
    }
    assert_eq!(keyboard.applied, 0);

    keyboard.behaviors.names.insert(LAYER, "Sticky Key");
    let ambiguous = ["add", "tap-dance:0", "bindings=Sticky Key:1"];
    assert_eq!(behavior(&mut keyboard, &ambiguous), Err(Kind::Usage));
    behavior(&mut keyboard, &["add", "tap-dance:0", "bindings=#2:1"]).unwrap();
    assert!(printed(&mut keyboard, "tap-dance:0").contains("bindings=#2:1\n"));

    keyboard.behaviors.api_version = 0;
    assert_eq!(
        behavior(&mut keyboard, &["set", "Mod-Tap", "retro_tap=true"]),
        Err(Kind::Failed)
    );
}

#[test]
fn discards_unsaved_behaviors_only_when_told_to() {
    let mut keyboard = Keyboard::new();
    let rules = |term| {
        Some(rb::Rules {
            kind: Some(rb::rules::Kind::HoldTap(rb::HoldTap {
                tapping_term_ms: term,
                ..hold_tap()
            })),
        })
    };
    keyboard
        .behaviors
        .staged
        .insert((MOD_TAP, 0), (rules(999), "Staged".into()));
    // Another behavior's unsaved changes do not matter.
    behavior(&mut keyboard, &["set", "#4", "retro_tap=true"]).unwrap();
    let args = ["set", "Mod-Tap", "retro_tap=true"];
    assert_eq!(behavior(&mut keyboard, &args), Err(Kind::Conflict));
    let refused = ["set", "Mod-Tap", "--discard-unsaved", "hold=Nope"];
    assert_eq!(behavior(&mut keyboard, &refused), Err(Kind::Usage));
    assert_eq!(keyboard.behaviors.staged.len(), 1);

    behavior(&mut keyboard, &[&args[..], &["--discard-unsaved"]].concat()).unwrap();
    let text = printed(&mut keyboard, "Mod-Tap");
    assert!(text.starts_with("name=\ntapping_term_ms=200\n"), "{text}");
    assert!(text.contains("retro_tap=true"));
}

#[test]
fn checks_the_behavior_when_the_response_is_lost() {
    for args in [
        &["set", "Mod-Tap", "retro_tap=true", "name=A"][..],
        &["reset", "Mod-Tap"],
    ] {
        let mut keyboard = Keyboard::new();
        behavior(&mut keyboard, &["set", "Mod-Tap", "name=B"]).unwrap();
        keyboard.lost = Lost::Response;
        assert_eq!(behavior(&mut keyboard, args), Ok(()), "{args:?}");
        assert_eq!(keyboard.applied, 2, "the request is not repeated");

        keyboard.lost = Lost::Request;
        let change = ["set", "Mod-Tap", "name=C"];
        assert_eq!(behavior(&mut keyboard, &change), Err(Kind::Failed));
    }
}

#[test]
fn subsystems_number_their_errors_the_same_way() {
    for code in 0..=8 {
        let name = pb::ErrorCode::try_from(code).unwrap().as_str_name();
        for other in [
            rb::ErrorCode::try_from(code).unwrap().as_str_name(),
            ps::ErrorCode::try_from(code).unwrap().as_str_name(),
            ds::ErrorCode::try_from(code).unwrap().as_str_name(),
            vt::ErrorCode::try_from(code).unwrap().as_str_name(),
            cb::ErrorCode::try_from(code).unwrap().as_str_name(),
            bt::ErrorCode::try_from(code).unwrap().as_str_name(),
        ] {
            assert_eq!(other, name);
        }
    }
}

fn sensor(keyboard: &mut Keyboard, args: &[&str]) -> Result<(), Kind> {
    let args = [&["rokibo", "sensor"], args].concat();
    let Ok(cli) = Cli::try_parse_from(args) else {
        return Err(Kind::Usage);
    };
    let Command::Sensor(command) = cli.command else {
        unreachable!()
    };
    let mut session = Session::open(keyboard).unwrap();
    session.timeout = Duration::from_millis(30);
    crate::sensor(&mut session, &command, false).map_err(|error| error.kind)
}

#[test]
fn changes_the_sensor_through_the_dongle_or_directly() {
    for source in [0, 2] {
        let mut keyboard = Keyboard::new();
        keyboard.sensor.source = source;
        sensor(&mut keyboard, &["get"]).unwrap();
        sensor(&mut keyboard, &["get", "cpi", "force_awake"]).unwrap();
        sensor(&mut keyboard, &["set", "cpi=1200", "force_awake=true"]).unwrap();
        assert_eq!(keyboard.applied, 1);
        assert_eq!(
            keyboard.sensor.values,
            ps::SensorSettings {
                cpi: Some(1200),
                force_awake: Some(true),
                ..Sensor::new().values
            }
        );
        let state = keyboard.sensor.state();
        let keys = [crate::sensor::Key::Cpi, crate::sensor::Key::ForceAwake];
        assert_eq!(
            crate::sensor::to_text(&state, &keys),
            "cpi=1200\nforce_awake=true\n"
        );
        assert_eq!(
            crate::sensor::to_json(&state, &keys),
            serde_json::json!({"cpi": 1200, "force_awake": true})
        );
    }
}

#[test]
fn refuses_wrong_sensor_arguments() {
    let mut keyboard = Keyboard::new();
    for args in [
        &["set"][..],
        &["set", "cpi"],
        &["set", "cpi=fast"],
        &["set", "cpi=-200"],
        &["set", "force_awake=1"],
        &["set", "dpi=800"],
        &["get", "dpi"],
        &["set", "cpi=800", "cpi=1000"],
        &["set", "cpi=850"],
    ] {
        assert_eq!(sensor(&mut keyboard, args), Err(Kind::Usage), "{args:?}");
    }
    assert_eq!(keyboard.applied, 0);
    keyboard.locked = true;
    for args in [&["get"][..], &["set", "cpi=800"]] {
        assert_eq!(sensor(&mut keyboard, args), Err(Kind::Locked));
    }
}

/// Every setting has to reach its own field.
#[test]
fn reads_back_each_sensor_setting() {
    for key in crate::sensor::Key::ALL {
        let value = if key == crate::sensor::Key::ForceAwake {
            "true"
        } else {
            "7"
        };
        let text = format!("{}={value}", key.name());
        let state = ps::SettingsState {
            values: Some(crate::sensor::settings_of(&[text.parse().unwrap()])),
            ..Default::default()
        };
        assert_eq!(
            crate::sensor::to_text(&state, &crate::sensor::Key::ALL),
            text + "\n"
        );
    }
}

#[test]
fn explains_a_missing_or_outdated_half() {
    let mut keyboard = Keyboard::new();
    keyboard.sensor.connected = false;
    assert_eq!(sensor(&mut keyboard, &["get"]), Err(Kind::Failed));
    for source in [0, 2] {
        let mut keyboard = Keyboard::new();
        keyboard.sensor.source = source;
        keyboard.sensor.api_version = 0;
        assert_eq!(
            sensor(&mut keyboard, &["set", "cpi=800"]),
            Err(Kind::Failed)
        );
        assert_eq!(keyboard.applied, 0);
    }
}

#[test]
fn reports_sensor_errors() {
    for (code, kind) in [
        (ps::ErrorCode::StorageFailed, Kind::Failed),
        (ps::ErrorCode::StateUnknown, Kind::Unknown),
        (ps::ErrorCode::PeripheralUnavailable, Kind::Failed),
    ] {
        let mut keyboard = Keyboard::new();
        keyboard.sensor.fail_with = Some(code);
        assert_eq!(sensor(&mut keyboard, &["set", "cpi=800"]), Err(kind));
    }
    let mut keyboard = Keyboard::new();
    keyboard.lost = Lost::Response;
    assert_eq!(sensor(&mut keyboard, &["set", "cpi=800"]), Ok(()));
    assert_eq!(keyboard.applied, 1, "the request is not repeated");
    let mut keyboard = Keyboard::new();
    keyboard.lost = Lost::Request;
    assert_eq!(
        sensor(&mut keyboard, &["set", "cpi=800"]),
        Err(Kind::Failed)
    );
}

#[test]
fn discards_unsaved_sensor_changes_only_when_told_to() {
    let mut keyboard = Keyboard::new();
    keyboard.sensor.staged = Some(ps::SensorSettings {
        rest1_sample_ms: Some(50),
        ..keyboard.sensor.values
    });
    assert_eq!(
        sensor(&mut keyboard, &["set", "cpi=800"]),
        Err(Kind::Conflict)
    );
    assert_eq!(
        sensor(&mut keyboard, &["set", "--discard-unsaved", "cpi=850"]),
        Err(Kind::Usage)
    );
    assert!(keyboard.sensor.staged.is_some());
    sensor(&mut keyboard, &["set", "--discard-unsaved", "cpi=800"]).unwrap();
    assert_eq!(keyboard.sensor.values.cpi, Some(800));
    assert_eq!(keyboard.sensor.values.rest1_sample_ms, Some(40));
}

fn local(keyboard: &mut Keyboard, args: &[&str]) -> Result<(), Kind> {
    let Ok(cli) = Cli::try_parse_from([&["rokibo"], args].concat()) else {
        return Err(Kind::Usage);
    };
    let mut session = Session::open(keyboard).unwrap();
    session.timeout = Duration::from_millis(30);
    match &cli.command {
        Command::Display(crate::DisplayCommand::Get { keys }) => {
            crate::local_get(&mut session, keys, false)
        }
        Command::Display(crate::DisplayCommand::Set(args)) => {
            crate::local_set(&mut session, args, false)
        }
        Command::Touchpad(crate::TouchpadCommand::Get { keys }) => {
            crate::local_get(&mut session, keys, true)
        }
        _ => unreachable!(),
    }
    .map_err(|error| error.kind)
}

#[test]
fn changes_the_display() {
    let mut keyboard = Keyboard::new();
    local(&mut keyboard, &["display", "get"]).unwrap();
    local(
        &mut keyboard,
        &["display", "set", "logo_ms=0", "layout_us=true"],
    )
    .unwrap();
    assert_eq!(keyboard.applied, 1);
    assert_eq!(
        keyboard.display.values,
        ds::Settings {
            logo_ms: Some(0),
            layout_us: Some(true),
            ..Display::new().values
        }
    );

    for args in [
        &["display", "set"][..],
        &["display", "set", "logo_ms"],
        &["display", "set", "logo_ms=-1"],
        &["display", "set", "layout_us=1"],
        &["display", "set", "zoom_counts=1"],
        &["display", "get", "zoom_counts"],
        &["display", "set", "logo_ms=1", "logo_ms=2"],
        &["display", "set", "battery_low=60"],
    ] {
        assert_eq!(local(&mut keyboard, args), Err(Kind::Usage), "{args:?}");
    }

    // Reading works while the keyboard is locked.
    keyboard.locked = true;
    local(&mut keyboard, &["display", "get", "logo_ms"]).unwrap();
    local(&mut keyboard, &["touchpad", "get"]).unwrap();
    assert_eq!(
        local(&mut keyboard, &["display", "set", "logo_ms=1"]),
        Err(Kind::Locked)
    );
    assert_eq!(keyboard.applied, 1);
}

/// Every setting has to reach its own field.
fn reads_back_each<S: Settings>() {
    for key in crate::local::Key::<S>::all() {
        let value = if S::SWITCHES.contains(&key.name) {
            crate::sensor::Value::Switch(true)
        } else {
            crate::sensor::Value::Number(7)
        };
        let mut values = S::default();
        values.assign(key.name, value);
        let state = crate::local::State {
            api_version: 1,
            values,
            unsaved: false,
            revision: 0,
        };
        assert_eq!(
            crate::local::to_json(&state, &crate::local::Key::all()),
            serde_json::json!({ key.name: value.to_json() })
        );
    }
}

#[test]
fn reads_back_each_display_and_touchpad_setting() {
    reads_back_each::<ds::Settings>();
    reads_back_each::<vt::Settings>();
    assert_eq!(crate::local::Key::<ds::Settings>::all().len(), 5);
    assert_eq!(crate::local::Key::<vt::Settings>::all().len(), 16);
}

#[test]
fn reports_display_errors() {
    let set = ["display", "set", "logo_ms=1"];
    for (code, kind) in [
        (ds::ErrorCode::StorageFailed, Kind::Failed),
        (ds::ErrorCode::StateUnknown, Kind::Unknown),
        (ds::ErrorCode::Conflict, Kind::Conflict),
    ] {
        let mut keyboard = Keyboard::new();
        keyboard.display.fail_with = Some(code);
        assert_eq!(local(&mut keyboard, &set), Err(kind));
    }
    let mut keyboard = Keyboard::new();
    keyboard.lost = Lost::Response;
    assert_eq!(local(&mut keyboard, &set), Ok(()));
    assert_eq!(keyboard.applied, 1, "the request is not repeated");
    let mut keyboard = Keyboard::new();
    keyboard.lost = Lost::Request;
    assert_eq!(local(&mut keyboard, &set), Err(Kind::Failed));

    let mut keyboard = Keyboard::new();
    keyboard.display.outdated = true;
    assert_eq!(
        local(&mut keyboard, &["display", "get"]),
        Err(Kind::Refused)
    );
    assert_eq!(Kind::Refused.exit_code(), 1);
    let mut session = Session::open(&mut keyboard).unwrap();
    crate::info(&mut session, "test", true).unwrap();
}

#[test]
fn discards_unsaved_display_changes_only_when_told_to() {
    let mut keyboard = Keyboard::new();
    keyboard.display.staged = Some(ds::Settings {
        auto_off_seconds: Some(99),
        ..keyboard.display.values
    });
    assert_eq!(
        local(&mut keyboard, &["display", "set", "logo_ms=1"]),
        Err(Kind::Conflict)
    );
    assert!(keyboard.display.staged.is_some());
    local(
        &mut keyboard,
        &["display", "set", "--discard-unsaved", "logo_ms=1"],
    )
    .unwrap();
    assert_eq!(keyboard.display.values.logo_ms, Some(1));
    assert_eq!(keyboard.display.values.auto_off_seconds, Some(15));
}

fn combo(keyboard: &mut Keyboard, args: &[&str]) -> Result<(), Kind> {
    let args = [&["rokibo", "combo"], args].concat();
    let Ok(cli) = Cli::try_parse_from(args) else {
        return Err(Kind::Usage);
    };
    let Command::Combo(command) = cli.command else {
        unreachable!()
    };
    let mut session = Session::open(keyboard).unwrap();
    session.timeout = Duration::from_millis(30);
    crate::combo(&mut session, &command, false).map_err(|error| error.kind)
}

/// What `combo get` prints, and its JSON.
fn printed_combo(keyboard: &mut Keyboard, slot: u32) -> (String, serde_json::Value) {
    let mut session = Session::open(keyboard).unwrap();
    let catalog = crate::behavior::Catalog::read(&mut session).unwrap();
    let state = crate::combo::get(&mut session, slot).unwrap();
    (
        crate::combo::to_text(&state, &catalog),
        crate::combo::to_json(&state, &catalog),
    )
}

#[test]
fn creates_changes_and_deletes_a_combo() {
    let mut keyboard = Keyboard::new();
    let add = ["add", "3", "positions=12,1", "binding=key:LSHFT+N2"];
    assert_eq!(
        combo(&mut keyboard, &["set", "3", "enabled=false"]),
        Err(Kind::Failed)
    );
    combo(&mut keyboard, &add).unwrap();
    assert_eq!(combo(&mut keyboard, &add), Err(Kind::Failed));
    let (text, json) = printed_combo(&mut keyboard, 3);
    assert_eq!(
        text,
        "name=\npositions=1,12\nbinding=key:LSHFT+N2\nlayers=all\nenabled=true\n\
         timeout_ms=0\nrequire_prior_idle_ms=0\nslow_release=default\n"
    );
    assert_eq!(json["settings"]["layers"], serde_json::Value::Null);
    assert_eq!(json["settings"]["slow_release"], serde_json::Value::Null);

    let set = [
        "set",
        "3",
        "name=二",
        "layers=31,1",
        "enabled=false",
        "slow_release=false",
        "timeout_ms=80",
        // Combos may use the behaviors that cannot be nested.
        "binding=Runtime Tap Dance:2",
    ];
    combo(&mut keyboard, &set).unwrap();
    assert_eq!(keyboard.applied, 2);
    let (text, json) = printed_combo(&mut keyboard, 3);
    assert_eq!(
        json["settings"],
        serde_json::json!({
            "name": "二", "positions": [1, 12], "binding": "Runtime Tap Dance:2", "layers": [1, 31],
            "enabled": false, "timeout_ms": 80, "require_prior_idle_ms": 0, "slow_release": false,
        })
    );

    // The output of get works as arguments of add.
    let copy = [&["add", "4"], &text.lines().collect::<Vec<_>>()[..]].concat();
    combo(&mut keyboard, &copy).unwrap();
    assert_eq!(printed_combo(&mut keyboard, 4).0, text);

    combo(&mut keyboard, &["list"]).unwrap();
    combo(&mut keyboard, &["delete", "3"]).unwrap();
    for command in ["get", "delete"] {
        assert_eq!(combo(&mut keyboard, &[command, "3"]), Err(Kind::Failed));
    }
    combo(&mut keyboard, &["get", "4"]).unwrap();
}

#[test]
fn sends_the_largest_combo() {
    let mut keyboard = Keyboard::new();
    // The framing escapes a byte of each "に".
    let positions: Vec<_> = (26..42).map(|position| position.to_string()).collect();
    let positions = format!("positions={}", positions.join(","));
    let name = format!("name={}", "に".repeat(21));
    let args = [
        "add",
        "7",
        &positions,
        &name,
        "binding=key:0xffffffff",
        "layers=0,31",
        "timeout_ms=65535",
        "require_prior_idle_ms=65535",
        "slow_release=true",
    ];
    combo(&mut keyboard, &args).unwrap();
    assert_eq!(keyboard.combos.slots[7].name.len(), 63);
}

#[test]
fn refuses_wrong_combo_arguments_before_unlocking() {
    let mut keyboard = Keyboard::new();
    keyboard.locked = true;
    for args in [
        &["add", "0", "positions=0,1"][..],
        &["add", "0", "binding=key:A"],
        &["add", "positions=0,1", "binding=key:A"],
        &["set", "0", "positions=1"],
        &["set", "0", "positions=1,1"],
        &["set", "0", "positions=1,65536"],
        &["set", "0", "layers=32"],
        &["set", "0", "layers="],
        &["set", "0", "timeout_ms=65536"],
        &["set", "0", "slow_release=none"],
        &["set", "0", "enabled=yes"],
        &["set", "0", "enabled=true", "enabled=true"],
        &["set", "0", "color=red"],
        &[
            "set",
            "0",
            "name=1234567890123456789012345678901234567890123456789012345678901234",
        ],
        &["defaults", "set", "timeout_ms=0"],
        &["defaults", "set", "enabled=true"],
    ] {
        assert_eq!(combo(&mut keyboard, args), Err(Kind::Usage), "{args:?}");
    }
    for args in [
        &["list"][..],
        &["get", "0"],
        &["set", "0", "enabled=true"],
        &["delete", "0"],
        &["defaults", "set", "timeout_ms=60"],
    ] {
        assert_eq!(combo(&mut keyboard, args), Err(Kind::Locked), "{args:?}");
    }
    combo(&mut keyboard, &["defaults", "get"]).unwrap();

    keyboard.locked = false;
    for args in [
        &["get", "8"][..],
        &["add", "0", "positions=0,1", "binding=Nope"],
        &["add", "0", "positions=0,42", "binding=key:A"],
    ] {
        assert_eq!(combo(&mut keyboard, args), Err(Kind::Usage), "{args:?}");
    }
    assert_eq!(keyboard.applied, 0);
}

#[test]
fn discards_unsaved_combos_only_when_told_to() {
    let mut keyboard = Keyboard::new();
    for slot in ["0", "1"] {
        combo(
            &mut keyboard,
            &["add", slot, "positions=0,1", "binding=key:A"],
        )
        .unwrap();
    }
    keyboard.combos.stage(0, "Staged");
    // Another combo's unsaved changes do not matter.
    combo(&mut keyboard, &["set", "1", "enabled=false"]).unwrap();
    let args = ["set", "0", "timeout_ms=70"];
    assert_eq!(combo(&mut keyboard, &args), Err(Kind::Conflict));
    let refused = ["set", "0", "--discard-unsaved", "binding=Nope"];
    assert_eq!(combo(&mut keyboard, &refused), Err(Kind::Usage));
    assert_eq!(keyboard.combos.slots[0].name, "Staged");
    combo(&mut keyboard, &[&args[..], &["--discard-unsaved"]].concat()).unwrap();
    assert_eq!(keyboard.combos.slots[0].name, "");
    assert_eq!(keyboard.combos.slots[0].timeout_ms, 70);
}

#[test]
fn checks_the_combo_when_the_response_is_lost() {
    for args in [
        &["set", "0", "name=B", "positions=5,4", "layers=2"][..],
        &["delete", "0"],
        &["defaults", "set", "timeout_ms=60", "slow_release=true"],
    ] {
        let mut keyboard = Keyboard::new();
        combo(
            &mut keyboard,
            &["add", "0", "positions=0,1", "binding=key:A"],
        )
        .unwrap();
        keyboard.lost = Lost::Request;
        assert_eq!(combo(&mut keyboard, args), Err(Kind::Failed), "{args:?}");
        keyboard.lost = Lost::Response;
        assert_eq!(combo(&mut keyboard, args), Ok(()), "{args:?}");
        assert_eq!(keyboard.applied, 2, "the request is not repeated");
    }
}

#[test]
fn handles_combos_that_cannot_run_and_older_firmware() {
    let mut keyboard = Keyboard::new();
    combo(
        &mut keyboard,
        &["add", "0", "positions=0,1", "binding=key:A"],
    )
    .unwrap();
    keyboard.combos.slots[0].behavior = Some(Default::default());
    let (text, json) = printed_combo(&mut keyboard, 0);
    assert!(!text.contains("binding="), "{text}");
    assert_eq!(json["settings"]["binding"], serde_json::Value::Null);
    combo(&mut keyboard, &["list"]).unwrap();
    combo(&mut keyboard, &["set", "0", "binding=key:B"]).unwrap();

    keyboard.combos.defaults.api_version = 0;
    for args in [
        &["list"][..],
        &["get", "0"],
        &["delete", "0"],
        &["defaults", "get"],
        &["defaults", "set", "timeout_ms=60"],
    ] {
        assert_eq!(combo(&mut keyboard, args), Err(Kind::Failed), "{args:?}");
    }
    assert_eq!(keyboard.applied, 2);
}

fn macros(keyboard: &mut Keyboard, args: &[&str], input: &str) -> Result<(), Kind> {
    let args = [&["rokibo", "macro"], args].concat();
    let Ok(mut cli) = Cli::try_parse_from(args) else {
        return Err(Kind::Usage);
    };
    if let Some((settings, single)) = cli.command.expandable() {
        crate::stdin::expand(settings, single, input.as_bytes()).map_err(|error| error.kind)?;
    }
    let Command::Macro(command) = cli.command else {
        unreachable!()
    };
    let mut session = Session::open(keyboard).unwrap();
    session.timeout = Duration::from_millis(30);
    crate::macros(&mut session, &command, false).map_err(|error| error.kind)
}

/// What `macro get` prints, and its JSON.
fn printed_macro(keyboard: &mut Keyboard, slot: u32) -> (String, serde_json::Value) {
    let mut session = Session::open(keyboard).unwrap();
    let catalog = crate::behavior::Catalog::read(&mut session).unwrap();
    let state = crate::macros::get(&mut session, slot).unwrap();
    (
        crate::macros::to_text(&state, &catalog),
        crate::macros::to_json(&state, &catalog),
    )
}

#[test]
fn creates_changes_and_deletes_a_macro() {
    let mut keyboard = Keyboard::new();
    let set = ["set", "3", "name=B"];
    assert_eq!(macros(&mut keyboard, &set, ""), Err(Kind::Failed));
    let add = [
        "add",
        "3",
        "name=署名",
        "text:a=Z ~ ",
        "step=delay:100",
        "press:key:LSHFT",
        "tap:Momentary Layer:1",
        "release:key:LSHFT",
        "keys:A,LSHFT+N1, ENTER",
    ];
    macros(&mut keyboard, &add, "").unwrap();
    assert_eq!(macros(&mut keyboard, &add, ""), Err(Kind::Failed));
    let (text, json) = printed_macro(&mut keyboard, 3);
    assert_eq!(
        text,
        "name=署名\nstep=text:a=Z ~ \nstep=delay:100\nstep=press:key:LSHFT\n\
         step=tap:Momentary Layer:1\nstep=release:key:LSHFT\nstep=keys:A,LSHFT+N1,RET\n"
    );
    assert_eq!(json["settings"]["steps"][1], "delay:100");

    // The output of get works as the input of add, whose own arguments come along.
    macros(&mut keyboard, &["add", "4", "name=写し", "-"], &text).unwrap();
    assert_eq!(keyboard.macros.slots[4].name, "写し");
    let twice = ["add", "5", "name=A", "name=B", "-"];
    assert_eq!(macros(&mut keyboard, &twice, &text), Err(Kind::Usage));
    let both = ["add", "5", "name=A", "delay:1", "-", "delay:2"];
    macros(&mut keyboard, &both, "name=B\nstep=text:b\n").unwrap();
    assert_eq!(
        printed_macro(&mut keyboard, 5).0,
        "name=A\nstep=delay:1\nstep=text:b\nstep=delay:2\n"
    );
    let steps = keyboard.macros.slots[3].steps.clone();
    assert_eq!(keyboard.macros.slots[4].steps, steps);

    // A new name keeps the steps, and new steps keep the name.
    macros(&mut keyboard, &set, "").unwrap();
    assert_eq!(keyboard.macros.slots[3].steps, steps);
    macros(&mut keyboard, &["set", "3", "tap:key:B"], "").unwrap();
    assert_eq!(
        printed_macro(&mut keyboard, 3).0,
        "name=B\nstep=tap:key:B\n"
    );

    macros(&mut keyboard, &["list"], "").unwrap();
    macros(&mut keyboard, &["delete", "3"], "").unwrap();
    for command in ["get", "delete"] {
        let args = [command, "3"];
        assert_eq!(macros(&mut keyboard, &args, ""), Err(Kind::Failed));
    }
    macros(&mut keyboard, &["get", "4"], "").unwrap();
}

#[test]
fn types_every_character_of_a_us_layout() {
    let mut keyboard = Keyboard::new();
    let printable: Vec<_> = (b' '..=b'~').map(char::from).collect();
    for part in printable.chunks(60) {
        let text: String = part.iter().collect();
        let args = ["set", "0", &format!("text:{text}")];
        keyboard.macros.slots[0].name = "A".into();
        macros(&mut keyboard, &args, "").unwrap();
        assert_eq!(
            printed_macro(&mut keyboard, 0).0,
            format!("name=A\nstep=text:{text}\n")
        );
    }
    let args = ["set", "0", "text:aA1!-_/?"];
    macros(&mut keyboard, &args, "").unwrap();
    let step = keyboard.macros.slots[0].steps[0].step.clone().unwrap();
    let mb::macro_step::Step::KeyTapSequence(keys) = step else {
        panic!("{step:?}")
    };
    assert_eq!(
        keys.packed_keys,
        [0x04, 0x84, 0x1e, 0x9e, 0x2d, 0xad, 0x38, 0xb8]
    );
}

#[test]
fn splits_a_long_macro_into_requests() {
    let mut keyboard = Keyboard::new();
    let steps = "delay:4294967295\n".repeat(42);
    let args = ["add", "0", "name=123456789012345678901234", "-"];
    macros(&mut keyboard, &args, &steps).unwrap();
    assert_eq!(keyboard.macros.slots[0].steps.len(), 42);
    // 253 bytes fit, 259 do not.
    let args = ["set", "0", "-"];
    let steps = "delay:4294967295\n".repeat(43);
    assert_eq!(macros(&mut keyboard, &args, &steps), Err(Kind::Usage));

    let text = "a".repeat(64);
    macros(&mut keyboard, &["set", "0", &format!("text:{text}")], "").unwrap();
    let args = ["set", "0", &format!("text:{text}"), "delay:1"];
    assert_eq!(macros(&mut keyboard, &args, ""), Err(Kind::Usage));
    assert_eq!(keyboard.applied, 2);
}

#[test]
fn refuses_wrong_macro_arguments_before_unlocking() {
    let mut keyboard = Keyboard::new();
    keyboard.locked = true;
    for args in [
        &["add", "0", "name=A"][..],
        &["add", "0", "tap:key:A"],
        &["add", "name=A", "tap:key:A"],
        &["set", "0"],
        &["set", "0", "name="],
        &["set", "0", "name=1234567890123456789012345"],
        &["set", "0", "name=A", "name=B"],
        &["set", "0", "step=Hello"],
        &["set", "0", "step=wait:1"],
        &["set", "0", "Hello"],
        &["set", "0", "nmae=Hello"],
        &["set", "0", "text:"],
        &["set", "0", "text:あ"],
        &["set", "0", "text:a\nb"],
        &["set", "0", "keys:"],
        &["set", "0", "keys:F1"],
        &["set", "0", "keys:LCTRL+A"],
        &["set", "0", "delay:-1"],
        &["set", "0", "-"],
        &["defaults", "set", "tap_ms=10001"],
        &["defaults", "set", "tap_ms=1", "tap_ms=2"],
        &["defaults", "set", "name=1"],
    ] {
        assert_eq!(
            macros(&mut keyboard, args, ""),
            Err(Kind::Usage),
            "{args:?}"
        );
    }
    for args in [
        &["get", "0"][..],
        &["set", "0", "name=A"],
        &["delete", "0"],
        &["defaults", "set", "tap_ms=60"],
    ] {
        assert_eq!(
            macros(&mut keyboard, args, ""),
            Err(Kind::Locked),
            "{args:?}"
        );
    }
    macros(&mut keyboard, &["list"], "").unwrap();
    macros(&mut keyboard, &["defaults", "get"], "").unwrap();

    keyboard.locked = false;
    macros(&mut keyboard, &["add", "1", "name=Taken", "tap:key:A"], "").unwrap();
    for args in [
        &["get", "8"][..],
        &["add", "0", "name=A", "tap:Nope"],
        &["add", "0", "name=Taken", "tap:key:A"],
    ] {
        assert_eq!(
            macros(&mut keyboard, args, ""),
            Err(Kind::Usage),
            "{args:?}"
        );
    }
    // 9 bytes of steps, 1 of the name and 7 of overhead.
    let add = ["add", "0", "name=A", "text:abcdef"];
    keyboard.macros.defaults.pool_bytes_used = 1024 - 16;
    assert_eq!(macros(&mut keyboard, &add, ""), Err(Kind::Usage));
    assert_eq!(keyboard.applied, 1);
    keyboard.macros.defaults.pool_bytes_used = 1024 - 17;
    macros(&mut keyboard, &add, "").unwrap();
}

#[test]
fn discards_unsaved_macros_only_when_told_to() {
    let mut keyboard = Keyboard::new();
    for (slot, name) in [("0", "name=A"), ("1", "name=B")] {
        macros(&mut keyboard, &["add", slot, name, "tap:key:A"], "").unwrap();
    }
    keyboard.macros.saved = Some(keyboard.macros.slots.clone());
    keyboard.macros.slots[0].name = "Staged".into();
    keyboard.macros.slots[0].unsaved = true;
    keyboard.macros.slots[0].revision += 1;
    // Another macro's unsaved changes do not matter.
    macros(&mut keyboard, &["set", "1", "delay:1"], "").unwrap();
    keyboard.macros.saved.as_mut().unwrap()[1] = keyboard.macros.slots[1].clone();
    let args = ["set", "0", "tap:key:B"];
    assert_eq!(macros(&mut keyboard, &args, ""), Err(Kind::Conflict));
    let refused = ["set", "0", "--discard-unsaved", "tap:Nope"];
    assert_eq!(macros(&mut keyboard, &refused, ""), Err(Kind::Usage));
    assert_eq!(keyboard.macros.slots[0].name, "Staged");
    let args = [&args[..], &["--discard-unsaved"]].concat();
    macros(&mut keyboard, &args, "").unwrap();
    assert_eq!(
        printed_macro(&mut keyboard, 0).0,
        "name=A\nstep=tap:key:B\n"
    );
}

#[test]
fn checks_the_macro_when_the_response_is_lost() {
    for args in [
        &["set", "0", "name=B", "delay:5"][..],
        &["delete", "0"],
        &["defaults", "set", "tap_ms=60"],
    ] {
        let mut keyboard = Keyboard::new();
        macros(&mut keyboard, &["add", "0", "name=A", "tap:key:A"], "").unwrap();
        keyboard.lost = Lost::Request;
        assert_eq!(
            macros(&mut keyboard, args, ""),
            Err(Kind::Failed),
            "{args:?}"
        );
        keyboard.lost = Lost::Response;
        assert_eq!(macros(&mut keyboard, args, ""), Ok(()), "{args:?}");
        assert_eq!(keyboard.applied, 2, "the request is not repeated");
    }
}

#[test]
fn refuses_macros_of_older_firmware() {
    let mut keyboard = Keyboard::new();
    keyboard.macros.defaults.api_version = 0;
    macros(&mut keyboard, &["list"], "").unwrap();
    for args in [
        &["get", "0"][..],
        &["add", "0", "name=A", "tap:key:A"],
        &["delete", "0"],
        &["defaults", "get"],
        &["defaults", "set", "tap_ms=60"],
    ] {
        assert_eq!(
            macros(&mut keyboard, args, ""),
            Err(Kind::Failed),
            "{args:?}"
        );
    }
    assert_eq!(keyboard.applied, 0);
}

fn bluetooth(keyboard: &mut Keyboard, args: &[&str]) -> Result<(), Kind> {
    let args = [&["rokibo", "bluetooth"], args].concat();
    let Command::Bluetooth(command) = Cli::try_parse_from(args).unwrap().command else {
        unreachable!()
    };
    let mut session = Session::open(keyboard).unwrap();
    session.timeout = Duration::from_millis(30);
    crate::bluetooth(&mut session, &command, false).map_err(|error| error.kind)
}

#[test]
fn changes_the_bluetooth_profiles_and_the_output() {
    let mut keyboard = Keyboard::new();
    bluetooth(&mut keyboard, &["select", "1"]).unwrap();
    bluetooth(&mut keyboard, &["rename", "1", "仕事用PC"]).unwrap();
    bluetooth(&mut keyboard, &["output", "ble"]).unwrap();
    let ble = &keyboard.bluetooth;
    assert!(ble.profiles[1].is_active && !ble.profiles[0].is_active);
    assert_eq!(ble.profiles[1].name, "仕事用PC");
    assert_eq!(ble.priority, bt::OutputPriority::Ble as i32);
    assert_eq!(
        crate::bluetooth::to_text(&ble.profiles[1]),
        "* 1  接続中  C6:05:04:03:02:01  仕事用PC"
    );
    assert_eq!(
        crate::bluetooth::to_text(&ble.profiles[2]),
        "  2  未ペアリング"
    );
    assert!(crate::bluetooth::to_json(&ble.profiles[2])["address"].is_null());

    bluetooth(&mut keyboard, &["rename", "1", ""]).unwrap();
    assert_eq!(keyboard.bluetooth.profiles[1].name, "");

    // Nothing is sent when the value is already there.
    keyboard.bluetooth.changes.clear();
    bluetooth(&mut keyboard, &["select", "1"]).unwrap();
    bluetooth(&mut keyboard, &["rename", "1", ""]).unwrap();
    bluetooth(&mut keyboard, &["output", "ble"]).unwrap();
    assert!(keyboard.bluetooth.changes.is_empty());
}

#[test]
fn unpairs_only_when_told_to() {
    let mut keyboard = Keyboard::new();
    assert_eq!(bluetooth(&mut keyboard, &["unpair", "1"]), Err(Kind::Usage));
    assert!(keyboard.bluetooth.changes.is_empty());
    bluetooth(&mut keyboard, &["unpair", "1", "--yes"]).unwrap();
    assert!(keyboard.bluetooth.profiles[1].is_open);
}

#[test]
fn refuses_wrong_bluetooth_arguments_before_unlocking() {
    let mut keyboard = Keyboard::new();
    keyboard.locked = true;
    for args in [
        &["select", "5"][..],
        &["rename", "0", "x"],
        &["rename", "1", "12345678901234567890123456789012"],
        &["rename", "1", "a\nb"],
        &["unpair", "0", "--yes"],
        &["unpair", "1"],
    ] {
        assert_eq!(bluetooth(&mut keyboard, args), Err(Kind::Usage), "{args:?}");
    }
    for args in [
        &["select", "1"][..],
        &["rename", "1", "x"],
        &["unpair", "1", "--yes"],
        &["output", "ble"],
    ] {
        assert_eq!(
            bluetooth(&mut keyboard, args),
            Err(Kind::Locked),
            "{args:?}"
        );
    }
    bluetooth(&mut keyboard, &["list"]).unwrap();
    bluetooth(&mut keyboard, &["output"]).unwrap();
    assert!(keyboard.bluetooth.changes.is_empty());
    keyboard.unlock_after = Some(2);
    bluetooth(&mut keyboard, &["select", "1", "--wait-unlock"]).unwrap();
}

#[test]
fn checks_bluetooth_when_the_response_is_lost() {
    for args in [
        &["select", "1"][..],
        &["rename", "1", "x"],
        &["unpair", "1", "--yes"],
        &["output", "ble"],
    ] {
        let mut keyboard = Keyboard::new();
        keyboard.lost = Lost::Response;
        assert_eq!(bluetooth(&mut keyboard, args), Ok(()), "{args:?}");
        let mut keyboard = Keyboard::new();
        keyboard.lost = Lost::Request;
        assert_eq!(
            bluetooth(&mut keyboard, args),
            Err(Kind::Unknown),
            "{args:?}"
        );
    }
}

fn keymap(keyboard: &mut Keyboard, args: &[&str], input: &str) -> Result<(), (Kind, String)> {
    let args = [&["rokibo", "keymap"], args].concat();
    let Ok(mut cli) = Cli::try_parse_from(args) else {
        return Err((Kind::Usage, String::new()));
    };
    let error = |error: crate::error::Error| (error.kind, error.to_string());
    if let Some((settings, single)) = cli.command.expandable() {
        crate::stdin::expand(settings, single, input.as_bytes()).map_err(error)?;
    }
    let Command::Keymap(command) = cli.command else {
        unreachable!()
    };
    let mut session = Session::open(keyboard).unwrap();
    session.timeout = Duration::from_millis(30);
    session.save_timeout = Duration::from_millis(60);
    crate::keymap(&mut session, &command, false).map_err(error)
}

fn kind(result: Result<(), (Kind, String)>) -> Result<(), Kind> {
    result.map_err(|(kind, _)| kind)
}

/// What `keymap get` prints for some keys, and its JSON.
fn printed_keys(
    keyboard: &mut Keyboard,
    id: u32,
    positions: &[u32],
) -> (String, serde_json::Value) {
    let mut session = Session::open(keyboard).unwrap();
    let catalog = crate::behavior::Catalog::read(&mut session).unwrap();
    let keymap = crate::keymap::read(&mut session).unwrap();
    let layer = crate::keymap::layer(&keymap, id).unwrap();
    let keys = crate::keymap::select(layer, positions).unwrap();
    (
        crate::keymap::to_text(&keys, &catalog),
        crate::keymap::to_json(layer, &keys, &catalog),
    )
}

#[test]
fn changes_the_keymap() {
    let mut keyboard = Keyboard::new();
    let set = [
        "set",
        "2",
        "3=Mod-Tap:LSHFT:A",
        "0=key:ESC",
        "39=Momentary Layer",
        "4=Mouse Key Press:MB2",
        "5=Mouse Key Press:4",
        "6=Bluetooth:Select Profile:0",
        "7=Bluetooth:0",
        "8=Runtime Tap Dance:15",
        "9=Transparent",
    ];
    keymap(&mut keyboard, &set, "").unwrap();
    assert_eq!(keyboard.keymap.set, [0, 3, 4, 5, 6, 7, 8, 39]);
    assert_eq!(keyboard.keymap.layers, keyboard.keymap.stored);
    let (text, json) = printed_keys(&mut keyboard, 2, &[0, 3, 4, 5, 6, 7, 8, 9, 39]);
    assert_eq!(
        text,
        "0=key:ESC\n3=Mod-Tap:LSHFT:A\n4=Mouse Key Press:MB2\n5=Mouse Key Press:4\n\
         6=Bluetooth:Select Profile:0\n7=Bluetooth:Clear\n8=Runtime Tap Dance:15\n\
         9=Transparent\n39=Momentary Layer:0\n"
    );
    assert_eq!(json["layer"], 2);
    assert_eq!(
        json["keys"][1],
        serde_json::json!({ "position": 3, "binding": "Mod-Tap:LSHFT:A" })
    );

    // The output of get changes nothing, and copies a layer.
    let (all, _) = printed_keys(&mut keyboard, 2, &[]);
    assert_eq!(all.lines().count(), 40);
    keymap(&mut keyboard, &["set", "2", "-"], &all).unwrap();
    assert_eq!(keyboard.keymap.saves, 1);
    keymap(&mut keyboard, &["set", "5", "-", "0=key:Q"], &all).unwrap();
    let (copy, _) = printed_keys(&mut keyboard, 5, &[]);
    assert_eq!(copy, all.replace("0=key:ESC", "0=key:Q"));

    for args in [&["list"][..], &["get", "2"], &["get", "2", "39", "0"]] {
        keymap(&mut keyboard, args, "").unwrap();
    }
}

#[test]
fn refuses_wrong_keymap_arguments_without_changing_anything() {
    let mut keyboard = Keyboard::new();
    keyboard.keymap.unsaved = true;
    for args in [
        &["get", "7"][..],
        &["get", "0", "40"],
        &["set", "0"],
        &["set", "0", "key:A"],
        &["set", "0", "x=key:A"],
        &["set", "0", "-1=key:A"],
        &["set", "0", "1=key:A", "1=key:B"],
        &["set", "0", "40=key:A"],
        &["set", "7", "0=key:A"],
        &["set", "0", "0=key:A", "1=key:NOPE"],
        &["set", "0", "1=Nope"],
        &["set", "0", "1=Momentary Layer:7"],
        &["set", "0", "1=Mod-Tap:LSHFT"],
        &["set", "0", "1=Mouse Key Press"],
        &["set", "0", "1=Mouse Key Press:MB9"],
        &["set", "0", "1=Mouse Key Press:3"],
        &["set", "0", "1=Bluetooth:Select Profile:5"],
        &["set", "0", "1=Bluetooth:Next Profile:1"],
        &["set", "0", "1=Transparent:1"],
        &["rename", "7", "A"],
        &["rename", "0", ""],
        &["rename", "0", "a\nb"],
        &["rename", "0", "ああああああab"],
    ] {
        let args = match args[0] {
            "get" => args.to_vec(),
            _ => [args, &["--discard-unsaved"]].concat(),
        };
        let result = keymap(&mut keyboard, &args, "");
        assert_eq!(kind(result), Err(Kind::Usage), "{args:?}");
    }
    assert!(keyboard.keymap.unsaved, "nothing is discarded");
    assert!(keyboard.keymap.set.is_empty());

    keyboard.locked = true;
    for args in [
        &["list"][..],
        &["get", "0"],
        &["set", "0", "0=key:A"],
        &["rename", "0", "A"],
    ] {
        assert_eq!(kind(keymap(&mut keyboard, args, "")), Err(Kind::Locked));
    }
    let wrong = ["set", "0", "key:A"];
    assert_eq!(kind(keymap(&mut keyboard, &wrong, "")), Err(Kind::Usage));
}

#[test]
fn discards_an_unsaved_keymap_only_when_told_to() {
    let mut keyboard = Keyboard::new();
    keyboard.keymap.layers[1].bindings[1].behavior_id = MOUSE as i32;
    keyboard.keymap.unsaved = true;
    for args in [["set", "0", "0=key:A"], ["rename", "0", "A"]] {
        let result = keymap(&mut keyboard, &args, "");
        assert_eq!(kind(result), Err(Kind::Conflict));
    }
    assert_eq!(keyboard.keymap.saves, 0);
    let args = ["set", "0", "0=key:A", "--discard-unsaved"];
    keymap(&mut keyboard, &args, "").unwrap();
    assert_eq!(
        keyboard.keymap.stored[1].bindings[1].behavior_id,
        TRANSPARENT as i32
    );
    assert_eq!(keyboard.keymap.layers, keyboard.keymap.stored);
}

#[test]
fn reports_what_a_failed_keymap_change_left() {
    let args = ["set", "0", "0=key:A", "1=key:B", "2=key:C"];

    let mut keyboard = Keyboard::new();
    keyboard.keymap.refuse = Some(1);
    let (kind, message) = keymap(&mut keyboard, &args, "").unwrap_err();
    assert_eq!(kind, Kind::Usage);
    assert!(message.contains("位置 1 の動作の引数"), "{message}");
    assert!(message.ends_with("設定は変わっていません。"), "{message}");
    assert_eq!(keyboard.keymap.layers, Keymap::new().layers);

    let mut keyboard = Keyboard::new();
    keyboard.keymap.save_only = Some(0);
    let (kind, message) = keymap(&mut keyboard, &args, "").unwrap_err();
    assert_eq!(kind, Kind::Failed);
    assert!(message.ends_with("設定は変わっていません。"), "{message}");

    let mut keyboard = Keyboard::new();
    keyboard.keymap.save_only = Some(1);
    let (kind, message) = keymap(&mut keyboard, &args, "").unwrap_err();
    assert_eq!(kind, Kind::Unknown);
    assert!(
        message.ends_with(
            "変わったキー:\n  0=key:A\n元のままのキー:\n  1=Transparent\n  2=Transparent"
        ),
        "{message}"
    );
    assert_eq!(keyboard.keymap.layers, keyboard.keymap.stored);
    // The same command finishes the change.
    keyboard.keymap.save_only = None;
    keyboard.keymap.set.clear();
    keymap(&mut keyboard, &args, "").unwrap();
    assert_eq!(keyboard.keymap.set, [1, 2]);

    // Every key was stored and something after them failed.
    let mut keyboard = Keyboard::new();
    keyboard.keymap.save_only = Some(3);
    keymap(&mut keyboard, &args, "").unwrap();
}

#[test]
fn checks_the_keymap_when_a_response_is_lost() {
    let args = ["set", "0", "0=key:A", "1=key:B"];
    for (lost, expected) in [
        (("set", Lost::Request), Err(Kind::Failed)),
        (("set", Lost::Response), Err(Kind::Failed)),
        (("save", Lost::Request), Err(Kind::Failed)),
        (("save", Lost::Response), Ok(())),
    ] {
        let mut keyboard = Keyboard::new();
        keyboard.keymap.lost = Some(lost);
        let result = keymap(&mut keyboard, &args, "");
        assert_eq!(kind(result), expected, "{}", lost.0);
        assert_eq!(keyboard.keymap.layers, keyboard.keymap.stored);
        assert!(!keyboard.keymap.unsaved);
    }

    let mut keyboard = Keyboard::new();
    keyboard.keymap.refuse = Some(1);
    keyboard.keymap.lost = Some(("discard", Lost::Request));
    let result = keymap(&mut keyboard, &args, "");
    assert_eq!(kind(result), Err(Kind::Unknown));
}

#[test]
fn renames_a_layer() {
    let mut keyboard = Keyboard::new();
    keymap(&mut keyboard, &["rename", "5", "ああああああa"], "").unwrap();
    assert_eq!(keyboard.keymap.stored[5].name, "ああああああa");

    // ZMK does not report another client's unsaved name, so the same name is stored, too.
    keyboard.keymap.layers[4].name = "B".into();
    keymap(&mut keyboard, &["rename", "4", "B"], "").unwrap();
    assert_eq!(keyboard.keymap.stored[4].name, "B");

    // A discard alone would keep the new name of a layer never renamed before.
    keyboard.keymap.save_only = Some(0);
    for layer in ["3", "4"] {
        let result = keymap(&mut keyboard, &["rename", layer, "C"], "");
        assert_eq!(kind(result), Err(Kind::Failed));
    }
    assert_eq!(keyboard.keymap.layers[3].name, "L3");
    assert_eq!(keyboard.keymap.layers[4].name, "B");

    keyboard.keymap.save_only = None;
    keyboard.keymap.lost = Some(("name", Lost::Response));
    let args = ["rename", "3", "C"];
    assert_eq!(kind(keymap(&mut keyboard, &args, "")), Err(Kind::Unknown));
    keyboard.keymap.lost = Some(("save", Lost::Response));
    assert_eq!(kind(keymap(&mut keyboard, &args, "")), Err(Kind::Unknown));
}

fn reset(keyboard: &mut Keyboard, args: &[&str]) -> Result<(), Kind> {
    let args = [&["rokibo", "reset"], args].concat();
    let Command::Reset { yes, unlock } = Cli::try_parse_from(args).unwrap().command else {
        unreachable!()
    };
    let mut session = Session::open(keyboard).unwrap();
    session.timeout = Duration::from_millis(30);
    session.reset_timeout = Duration::from_millis(60);
    let result = crate::reset(&mut session, yes, &unlock).map_err(|error| error.kind);
    assert_eq!(session.timeout, Duration::from_millis(30));
    result
}

/// A keyboard with a changed sensor setting.
fn changed_keyboard() -> Keyboard {
    let mut keyboard = Keyboard::new();
    keyboard.api_version = 2;
    keyboard.sensor.values.cpi = Some(1200);
    keyboard
}

#[test]
fn resets_through_the_dongle_or_directly() {
    for source in [0, 2] {
        let mut keyboard = changed_keyboard();
        keyboard.sensor.source = source;
        assert_eq!(reset(&mut keyboard, &["--yes"]), Ok(()));
        assert_eq!(keyboard.resets, 1);
        assert_eq!(keyboard.sensor.values.cpi, Some(600));
    }
}

#[test]
fn refuses_to_reset_without_changing_anything() {
    let mut keyboard = changed_keyboard();
    assert_eq!(reset(&mut keyboard, &[]), Err(Kind::Usage));
    keyboard.locked = true;
    assert_eq!(reset(&mut keyboard, &[]), Err(Kind::Usage));
    assert_eq!(reset(&mut keyboard, &["--yes"]), Err(Kind::Locked));
    keyboard.locked = false;
    keyboard.sensor.connected = false;
    assert_eq!(reset(&mut keyboard, &["--yes"]), Err(Kind::Failed));
    keyboard.sensor.connected = true;
    keyboard.api_version = 1;
    assert_eq!(reset(&mut keyboard, &["--yes"]), Err(Kind::Failed));
    assert_eq!(keyboard.resets, 0);

    keyboard.api_version = 2;
    keyboard.locked = true;
    keyboard.unlock_after = Some(2);
    assert_eq!(reset(&mut keyboard, &["--yes", "--wait-unlock"]), Ok(()));
    assert_eq!(keyboard.resets, 1);
}

#[test]
fn reports_an_unfinished_reset() {
    for lost in [Lost::Request, Lost::Response] {
        let mut keyboard = changed_keyboard();
        keyboard.lost = lost;
        assert_eq!(reset(&mut keyboard, &["--yes"]), Err(Kind::Unknown));
    }
    let mut keyboard = changed_keyboard();
    keyboard.fail_reset = true;
    assert_eq!(reset(&mut keyboard, &["--yes"]), Err(Kind::Unknown));
    let mut keyboard = changed_keyboard();
    keyboard.keep_sensor = true;
    assert_eq!(reset(&mut keyboard, &["--yes"]), Err(Kind::Unknown));
}

/// Runs a command that changes settings, with `input` as its standard input.
fn piped(keyboard: &mut Keyboard, args: &[&str], input: &str) -> Result<(), Kind> {
    let mut cli = Cli::try_parse_from([&["rokibo"], args].concat()).map_err(|_| Kind::Usage)?;
    let (settings, single) = cli.command.expandable().unwrap();
    crate::stdin::expand(settings, single, input.as_bytes()).map_err(|error| error.kind)?;
    let mut session = Session::open(keyboard).unwrap();
    session.timeout = Duration::from_millis(30);
    match &cli.command {
        Command::Set(args) => crate::set(&mut session, args, false),
        Command::Sensor(command) => crate::sensor(&mut session, command, false),
        Command::Display(crate::DisplayCommand::Set(args)) => {
            crate::local_set(&mut session, args, false)
        }
        Command::Touchpad(crate::TouchpadCommand::Set(args)) => {
            crate::local_set(&mut session, args, false)
        }
        Command::Behavior(command) => crate::behavior(&mut session, command, false),
        Command::Combo(command) => crate::combo(&mut session, command, false),
        Command::Macro(command) => crate::macros(&mut session, command, false),
        _ => unreachable!(),
    }
    .map_err(|error| error.kind)
}

#[test]
fn copies_a_behavior_and_a_combo_from_the_standard_input() {
    let mut keyboard = Keyboard::new();
    let bindings = "bindings=key:ESC,Momentary Layer:1";
    behavior(&mut keyboard, &["add", "tap-dance:0", "name=A B", bindings]).unwrap();
    let text = printed(&mut keyboard, "tap-dance:0");
    let add = ["behavior", "add", "tap-dance:1", "-", "name=写し"];
    piped(&mut keyboard, &add, &text).unwrap();
    assert_eq!(
        printed(&mut keyboard, "tap-dance:1"),
        text.replace("A B", "写し")
    );
    piped(
        &mut keyboard,
        &["behavior", "set", "tap-dance:1", "-"],
        &text,
    )
    .unwrap();
    assert_eq!(printed(&mut keyboard, "tap-dance:1"), text);

    let add = ["add", "0", "positions=0,1", "binding=Momentary Layer:1"];
    combo(&mut keyboard, &add).unwrap();
    let (text, _) = printed_combo(&mut keyboard, 0);
    let add = ["combo", "add", "1", "-", "positions=2,3"];
    piped(&mut keyboard, &add, &text).unwrap();
    let copy = text.replace("positions=0,1", "positions=2,3");
    assert_eq!(printed_combo(&mut keyboard, 1).0, copy);
    piped(&mut keyboard, &["combo", "set", "1", "-"], "enabled=false").unwrap();
    let copy = copy.replace("enabled=true", "enabled=false");
    assert_eq!(printed_combo(&mut keyboard, 1).0, copy);
}

#[test]
fn copies_a_mod_morph_and_a_hold_tap_from_the_standard_input() {
    let mut keyboard = Keyboard::new();
    let morph = ["normal=key:BSPC", "morph=key:DEL", "mods=LSHFT,RSHFT"];
    let add = [&["add", "mod-morph:0"], &morph[..]].concat();
    behavior(&mut keyboard, &add).unwrap();
    let text = printed(&mut keyboard, "mod-morph:0");
    let add = ["behavior", "add", "mod-morph:1", "-"];
    piped(&mut keyboard, &add, &text).unwrap();
    assert_eq!(printed(&mut keyboard, "mod-morph:1"), text);

    let set = ["set", "#4", "hold=Momentary Layer", "flavor=balanced"];
    behavior(&mut keyboard, &[&set[..], &["name=Thumb"]].concat()).unwrap();
    let text = printed(&mut keyboard, "Thumb");
    piped(&mut keyboard, &["behavior", "set", "Thumb", "-"], &text).unwrap();
    assert_eq!(printed(&mut keyboard, "Thumb"), text);

    // The behaviors of some hold-taps are fixed.
    let before = printed(&mut keyboard, "Mod-Tap");
    let set = ["behavior", "set", "Mod-Tap", "-"];
    assert_eq!(piped(&mut keyboard, &set, &text), Err(Kind::Usage));
    assert_eq!(printed(&mut keyboard, "Mod-Tap"), before);
    let own = |line: &&str| {
        !["name=", "hold=", "tap="]
            .iter()
            .any(|key| line.starts_with(key))
    };
    let rest: Vec<_> = text.lines().filter(own).collect();
    piped(&mut keyboard, &set, &rest.join("\n")).unwrap();
    let after = printed(&mut keyboard, "Mod-Tap");
    assert!(after.contains("flavor=balanced\n") && after.contains("hold=Key Press\n"));
}

#[test]
fn restores_settings_from_the_standard_input() {
    let mut keyboard = Keyboard::new();
    let text = "trackball.sensitivity=3/2\ntrackball.scroll_layers=5,6\n";
    let args = ["set", "trackball.scroll_layers=none", "-"];
    piped(&mut keyboard, &args, text).unwrap();
    assert_eq!(keyboard.config.pointer_scale, ratio(3, 2));
    assert_eq!(keyboard.config.scroll_layers, 0);

    let text = crate::sensor::to_text(&keyboard.sensor.state(), &crate::sensor::Key::ALL);
    piped(&mut keyboard, &["sensor", "set", "-", "cpi=1200"], &text).unwrap();
    let values = ps::SensorSettings {
        cpi: Some(1200),
        ..Sensor::new().values
    };
    assert_eq!(keyboard.sensor.values, values);

    let args = ["display", "set", "-"];
    piped(&mut keyboard, &args, "logo_ms=0\r\nlayout_us=true\r\n").unwrap();
    assert_eq!(keyboard.display.values.logo_ms, Some(0));
    assert_eq!(keyboard.display.values.layout_us, Some(true));

    let args = ["combo", "defaults", "set", "-"];
    piped(&mut keyboard, &args, "timeout_ms=60\nslow_release=true\n").unwrap();
    let args = ["macro", "defaults", "set", "-"];
    piped(&mut keyboard, &args, "tap_ms=40\n").unwrap();
    let mut session = Session::open(&mut keyboard).unwrap();
    assert_eq!(crate::combo::defaults(&mut session).unwrap().timeout_ms, 60);
}

#[test]
fn refuses_wrong_settings_from_the_standard_input() {
    for args in [
        &["set"][..],
        &["sensor", "set"],
        &["display", "set"],
        &["touchpad", "set"],
        &["behavior", "set", "tap-dance:0"],
        &["behavior", "add", "tap-dance:0"],
        &["combo", "set", "0"],
        &["combo", "add", "0"],
        &["combo", "defaults", "set"],
        &["macro", "defaults", "set"],
    ] {
        let mut keyboard = Keyboard::new();
        // Mistakes come before the lock.
        keyboard.locked = true;
        let args = [args, &["-"]].concat();
        for input in ["", "cpi", "unknown=1"] {
            let result = piped(&mut keyboard, &args, input);
            assert_eq!(result, Err(Kind::Usage), "{args:?} {input}");
        }
        assert_eq!(keyboard.applied, 0);
    }
}

fn export(keyboard: &mut Keyboard, kinds: &[crate::file::Kind]) -> Result<String, Kind> {
    let mut session = Session::open(keyboard).unwrap();
    session.timeout = Duration::from_millis(200);
    crate::file::export(&mut session, kinds).map_err(|error| error.kind)
}

fn apply(keyboard: &mut Keyboard, args: &[&str], file: &str) -> Result<(), (Kind, String)> {
    let all = ["rokibo", "apply", "-"].iter().chain(args);
    let Command::Apply(args) = Cli::try_parse_from(all).unwrap().command else {
        panic!();
    };
    let sections = crate::file::read(&args.file, file.as_bytes());
    sections
        .and_then(|sections| {
            let mut session = Session::open(keyboard)?;
            session.timeout = Duration::from_millis(200);
            session.save_timeout = Duration::from_millis(200);
            crate::apply(&mut session, &sections, &args, false)
        })
        .map_err(|error| (error.kind, error.to_string()))
}

/// A keyboard with something in every kind of slot.
fn filled_keyboard() -> Keyboard {
    let mut keyboard = Keyboard::new();
    let file = "\
[macro 0]
name=A
step=text:  a b\x20
step=tap:key:ENTER
[macro 1]
name=B
step=delay:5
[behavior tap-dance:2]
bindings=key:ESC,key:CAPS
[behavior mod-morph:1]
normal=key:BSPC
morph=key:DEL
mods=LSHFT
[combo 3]
name=Esc
positions=0,1
binding=key:ESC
[keymap 2]
name=Sym
30=Runtime Macro:0
";
    // The simulated keyboard has no macro behavior.
    let file = file.replace("Runtime Macro:0", "key:ESC");
    apply(&mut keyboard, &[], &file).unwrap();
    keyboard.applied = 0;
    keyboard.keymap.set.clear();
    keyboard.keymap.saves = 0;
    keyboard
}

#[test]
fn applies_an_exported_file_without_sending_anything() {
    let mut keyboard = filled_keyboard();
    let file = export(&mut keyboard, &[]).unwrap();
    assert!(file.contains("\nstep=text:  a b \n"));
    assert!(file.contains("[unused]\ncombo=0,1,2,4,5,6,7\nmacro=2,3,4,5,6,7\nmod-morph=0,2,"));
    assert_eq!(apply(&mut keyboard, &[], &file), Ok(()));
    // Editors may change the line ends and add a mark at the start.
    let windows = format!("\u{feff}{}", file.replace('\n', "\r\n"));
    assert_eq!(apply(&mut keyboard, &[], &windows), Ok(()));
    assert_eq!((keyboard.applied, keyboard.keymap.saves), (0, 0));
}

#[test]
fn restores_every_kind_of_setting() {
    let mut keyboard = filled_keyboard();
    let before = export(&mut keyboard, &[]).unwrap();
    let changes = "\
[macro 0]
step=delay:1
[macro 5]
name=New
text:x
[macro defaults]
tap_ms=40
[behavior Mod-Tap]
tapping_term_ms=180
[behavior tap-dance:2]
name=TD
[behavior tap-dance:3]
bindings=key:A
[combo 0]
positions=2,3
binding=key:A
[combo 3]
timeout_ms=40
[combo defaults]
slow_release=true
[keymap 0]
name=Zero
3=key:A
39=key:B
[keymap 6]
0=key:C
[trackball]
trackball.sensitivity=3/2
[display]
auto_off_seconds=99
[sensor]
cpi=1200
";
    assert_eq!(apply(&mut keyboard, &["--dry-run"], changes), Ok(()));
    assert_eq!(export(&mut keyboard, &[]).unwrap(), before);
    assert_eq!((keyboard.applied, keyboard.keymap.saves), (0, 0));

    assert_eq!(apply(&mut keyboard, &[], changes), Ok(()));
    let after = export(&mut keyboard, &[]).unwrap();
    for line in changes.lines().filter(|line| *line != "text:x") {
        let line = line.replace("3/2", "1.5");
        assert!(after.lines().any(|it| it == line), "{line}");
    }
    // What the file leaves out stays.
    assert_eq!(keyboard.macros.slots[0].name, "A");
    assert_eq!(keyboard.macros.slots[1].name, "B");
    assert_eq!(keyboard.combos.slots[3].name, "Esc");
    assert_eq!(keyboard.keymap.set, [3, 39, 0]);

    assert_eq!(apply(&mut keyboard, &[], &before), Ok(()));
    assert_eq!(export(&mut keyboard, &[]).unwrap(), before);
    assert!(keyboard.macros.slots[5].name.is_empty());
}

#[test]
fn a_section_takes_precedence_over_an_unused_slot() {
    let mut keyboard = filled_keyboard();
    let file = "[unused]\ncombo=3,4\nmacro=0\n[combo 3]\nname=X\n";
    assert_eq!(apply(&mut keyboard, &[], file), Ok(()));
    assert_eq!(keyboard.combos.slots[3].name, "X");
    assert!(keyboard.macros.slots[0].name.is_empty());
    assert_eq!(keyboard.applied, 2);
}

#[test]
fn reports_all_mistakes_in_a_file_with_their_lines() {
    let mut keyboard = filled_keyboard();
    let fails = |keyboard: &mut Keyboard, file: &str, expected: &[&str]| {
        let (kind, message) = apply(keyboard, &[], file).unwrap_err();
        assert_eq!(kind, Kind::Usage, "{message}");
        for expected in expected {
            assert!(message.contains(expected), "{expected} in {message}");
        }
        let lines = message.lines().count() - 1;
        assert_eq!(lines, expected.len(), "{message}");
        assert_eq!((keyboard.applied, keyboard.keymap.saves), (0, 0));
    };
    // Found without the keyboard.
    fails(
        &mut keyboard,
        "a=1\nb=2\n[combo 0]\ntimeout_ms=x\nfoo=1\n[foo]\nbar=1\n[combo 0]\n[sensor]\ncpi=1\ncpi=2\n",
        &[
            "1行目",
            "4行目 [combo 0]",
            "5行目 [combo 0]",
            "6行目 [foo]",
            "8行目 [combo 0]",
            "9行目 [sensor]",
        ],
    );
    fails(
        &mut keyboard,
        "[unused]\nkeymap=1\nmacro=a\n",
        &["2行目", "3行目"],
    );
    fails(&mut keyboard, "[combo 0\n", &["1行目"]);
    // Found with it.
    fails(
        &mut keyboard,
        "\
[combo 1]
name=x
[combo 3]
binding=Foo
positions=0,40
[combo 99]
[keymap 0]
1=key:NOPE
40=key:A
[keymap 9]
[trackball]
trackball.scroll_layers=20
[unused]
combo=98
[macro 1]
name=A
",
        &[
            "1行目 [combo 1]",
            "4行目",
            "5行目",
            "6行目 [combo 99]",
            "8行目",
            "9行目",
            "10行目 [keymap 9]",
            "12行目",
            "14行目 [unused]",
            "15行目 [macro 1]",
        ],
    );
    fails(&mut keyboard, "[macro 1]\nname=A\n", &["1行目 [macro 1]"]);
    fails(
        &mut keyboard,
        "[behavior Mod-Tap]\n[behavior #3]\n",
        &["2行目"],
    );
    for empty in ["", "# only a comment\n\n"] {
        assert_eq!(apply(&mut keyboard, &[], empty).unwrap_err().0, Kind::Usage);
    }
}

#[test]
fn keeps_values_that_cannot_be_read_back() {
    let mut keyboard = filled_keyboard();
    // The firmware no longer has this behavior.
    keyboard.keymap.layers[0].bindings[5].behavior_id = 77;
    keyboard.keymap.stored = keyboard.keymap.layers.clone();
    let file = export(&mut keyboard, &[crate::file::Kind::Keymap]).unwrap();
    assert!(file.contains("\n5=#77\n"));
    assert_eq!(apply(&mut keyboard, &[], &file), Ok(()));
    let moved = file.replace("\n6=Transparent\n", "\n6=#77\n");
    assert_eq!(
        apply(&mut keyboard, &[], &moved).unwrap_err().0,
        Kind::Usage
    );
    assert_eq!(keyboard.keymap.saves, 0);
}

#[test]
fn stops_at_the_first_failure_and_goes_on_when_run_again() {
    let mut keyboard = filled_keyboard();
    let file = "[sensor]\ncpi=800\n[combo 3]\nname=X\n[keymap 0]\nname=N\n1=key:A\n2=key:B\n";
    keyboard.keymap.save_only = Some(1);
    let (kind, message) = apply(&mut keyboard, &[], file).unwrap_err();
    assert_eq!(kind, Kind::Unknown);
    assert!(
        message.contains("\n保存済み: [sensor]、[combo 3]\n"),
        "{message}"
    );
    assert!(message.contains("\n未実行: [keymap 0] name\n"), "{message}");
    assert_eq!(keyboard.keymap.layers[0].name, "L0");

    let applied = keyboard.applied;
    keyboard.keymap.save_only = None;
    keyboard.keymap.set.clear();
    assert_eq!(apply(&mut keyboard, &[], file), Ok(()));
    assert_eq!(keyboard.keymap.set, [2]);
    assert_eq!(keyboard.keymap.layers[0].name, "N");
    assert_eq!(keyboard.applied, applied);

    // Nothing was stored, so the kind of the failure is known.
    keyboard.sensor.fail_with = Some(ps::ErrorCode::StorageFailed);
    let file = "[combo 3]\nname=Y\n[sensor]\ncpi=1000\n";
    let (kind, message) = apply(&mut keyboard, &[], file).unwrap_err();
    assert_eq!(kind, Kind::Failed);
    assert!(
        message.contains("\n保存済み: なし\n未実行: [combo 3]"),
        "{message}"
    );
    assert_eq!(keyboard.combos.slots[3].name, "X");
}

#[test]
fn applies_over_unsaved_changes_only_when_told_to() {
    let mut keyboard = filled_keyboard();
    keyboard.combos.stage(3, "Staged");
    // Even if the unsaved value is the wanted one, as it would be lost in a restart.
    for file in ["[combo 3]\nname=Staged\n", "[combo 3]\nname=Z\n"] {
        assert_eq!(
            apply(&mut keyboard, &[], file).unwrap_err().0,
            Kind::Conflict
        );
        assert_eq!(
            apply(&mut keyboard, &["--dry-run"], file).unwrap_err().0,
            Kind::Conflict
        );
    }
    // Settings that the file does not name do not matter.
    assert_eq!(
        apply(
            &mut keyboard,
            &[],
            "[combo 0]\npositions=1,2\nbinding=key:A\n"
        ),
        Ok(())
    );

    let file = "[combo 3]\nname=Staged\n";
    assert_eq!(
        apply(&mut keyboard, &["--dry-run", "--discard-unsaved"], file),
        Ok(())
    );
    assert!(keyboard.combos.slots[3].unsaved);
    assert_eq!(apply(&mut keyboard, &["--discard-unsaved"], file), Ok(()));
    let combo = &keyboard.combos.slots[3];
    assert_eq!((combo.name.as_str(), combo.unsaved), ("Staged", false));

    keyboard.keymap.layers[1].bindings[0].behavior_id = KEY_PRESS as i32;
    keyboard.keymap.unsaved = true;
    let file = "[keymap 0]\n0=key:A\n";
    assert_eq!(
        apply(&mut keyboard, &[], file).unwrap_err().0,
        Kind::Conflict
    );
    assert_eq!(apply(&mut keyboard, &["--discard-unsaved"], file), Ok(()));
    assert_eq!(
        keyboard.keymap.stored[1].bindings[0].behavior_id,
        TRANSPARENT as i32
    );
}

#[test]
fn does_not_apply_or_export_while_locked() {
    let mut keyboard = filled_keyboard();
    keyboard.locked = true;
    let file = "[combo 3]\nname=Z\n";
    assert_eq!(apply(&mut keyboard, &[], file).unwrap_err().0, Kind::Locked);
    assert_eq!(
        apply(&mut keyboard, &["--dry-run"], file).unwrap_err().0,
        Kind::Locked
    );
    assert!(export(&mut keyboard, &[crate::file::Kind::Trackball]).is_ok());
}

#[test]
fn exports_nothing_when_a_half_is_missing() {
    use crate::file::Kind::{Combo, Display};
    let mut keyboard = filled_keyboard();
    keyboard.sensor.connected = false;
    assert_eq!(export(&mut keyboard, &[]), Err(Kind::Failed));
    let file = export(&mut keyboard, &[Display, Combo, Combo]).unwrap();
    assert!(file.starts_with("[combo 3]\n"));
    assert_eq!(file.matches("[combo defaults]").count(), 1);
    assert!(!file.contains("macro="));
    let (kind, _) =
        apply(&mut keyboard, &[], "[combo 3]\nname=Z\n[sensor]\ncpi=800\n").unwrap_err();
    assert_eq!(kind, Kind::Failed);
    assert_eq!(keyboard.applied, 0);
}

#[test]
fn orders_macros_so_that_names_and_memory_suffice() {
    use crate::macros::{Change, Planned, order, parse, plan};
    let catalog = {
        let mut keyboard = Keyboard::new();
        let mut session = Session::open(&mut keyboard).unwrap();
        crate::behavior::Catalog::read(&mut session).unwrap()
    };
    let detail = |slot, name: &str, encoded_size| mb::MacroDetail {
        slot,
        name: name.into(),
        encoded_size,
        ..Default::default()
    };
    let change = |before: &mb::MacroDetail, settings: &[String]| {
        let wanted = parse(settings, false).unwrap();
        let plan = plan(&catalog, before, &Change::Set(&wanted)).unwrap();
        Planned {
            before: before.clone(),
            plan,
        }
    };
    let text = |length| format!("text:{}", "a".repeat(length));
    let (a, b) = (detail(0, "A", 20), detail(1, "B", 60));
    let list = mb::ListMacrosResponse {
        macros: [&a, &b]
            .map(|it| mb::MacroSummary {
                slot: it.slot,
                name: it.name.clone(),
                encoded_size: it.encoded_size,
                ..Default::default()
            })
            .to_vec(),
        max_macro_bytes: 256,
        max_name_length: 24,
    };
    // Full: two names, the steps and 7 bytes each.
    let settings = mb::MacroGlobalSettings {
        pool_bytes_used: 96,
        pool_bytes_total: 96,
        ..Default::default()
    };
    let slots = |changes: Vec<Planned>| {
        order(&settings, &list, changes)
            .map(|it| it.iter().map(|it| it.before.slot).collect::<Vec<_>>())
            .map_err(|(slot, _)| slot)
    };
    // The second has to shrink before the first can grow.
    assert_eq!(
        slots(vec![change(&a, &[text(50)]), change(&b, &[text(10)])]),
        Ok(vec![1, 0])
    );
    assert_eq!(slots(vec![change(&a, &[text(50)])]), Err(0));
    // A name has to be free before it can be used.
    let name = |name: &str| [format!("name={name}")];
    assert_eq!(
        slots(vec![change(&a, &name("B")), change(&b, &name("C"))]),
        Ok(vec![1, 0])
    );
    assert!(slots(vec![change(&a, &name("B")), change(&b, &name("A"))]).is_err());
    assert!(slots(vec![change(&a, &name("C")), change(&b, &name("C"))]).is_err());
    let delete = Planned {
        before: b.clone(),
        plan: plan(&catalog, &b, &Change::Delete).unwrap(),
    };
    assert_eq!(slots(vec![change(&a, &name("B")), delete]), Ok(vec![1, 0]));
}

#[test]
fn puts_back_a_key_that_was_built_without_its_page() {
    let mut keyboard = Keyboard::new();
    // `LS(0x87)` in the keymap, which the keyboard refuses from a client.
    let built = km::BehaviorBinding {
        behavior_id: KEY_PRESS as i32,
        param1: 0x0200_0087,
        param2: 0,
    };
    keyboard.keymap.layers[3].bindings[20] = built;
    keyboard.keymap.stored = keyboard.keymap.layers.clone();
    let file = export(&mut keyboard, &[crate::file::Kind::Keymap]).unwrap();
    assert!(file.contains("\n20=key:0x2000087\n"));
    assert_eq!(apply(&mut keyboard, &[], &file), Ok(()));
    assert_eq!(keyboard.keymap.saves, 0);

    assert_eq!(apply(&mut keyboard, &[], "[keymap 3]\n20=key:A\n"), Ok(()));
    assert_eq!(apply(&mut keyboard, &[], &file), Ok(()));
    let now = keyboard.keymap.stored[3].bindings[20];
    assert_eq!(now.param1, 0x0207_0087);
    // The same key, so there is nothing left to change.
    let saves = keyboard.keymap.saves;
    assert_eq!(apply(&mut keyboard, &[], &file), Ok(()));
    assert_eq!(keyboard.keymap.saves, saves);
}

#[test]
fn does_not_overwrite_what_another_client_changes_meanwhile() {
    for file in ["[keymap 0]\n0=key:A\n", "[keymap 0]\nname=Mine\n"] {
        let mut keyboard = Keyboard::new();
        // The plan reads the keymap twice.
        keyboard.keymap.change_after = Some(2);
        let (kind, message) = apply(&mut keyboard, &[], file).unwrap_err();
        assert_eq!(kind, Kind::Conflict, "{message}");
        assert_eq!(keyboard.keymap.layers[0].name, "Other");
        assert_eq!(keyboard.keymap.saves, 0);
    }
}
