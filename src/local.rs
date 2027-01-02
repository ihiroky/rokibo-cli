//! Settings that the connected device stores itself: the display of the dongle and the virtual
//! touchpad. Their subsystems use the same messages apart from the fields.

use std::fmt::{Debug, Write};
use std::marker::PhantomData;
use std::str::FromStr;

use crate::error::{Error, Kind, Result, device_error};
use crate::sensor::Value;
use crate::session::{Port, Session, unexpected};

pub enum Request<S> {
    Get,
    Apply { revision: u32, values: S },
    Discard,
}

#[derive(Clone)]
pub struct State<S> {
    pub api_version: u32,
    pub values: S,
    pub unsaved: bool,
    pub revision: u32,
}

/// The values of one subsystem. In a request, missing ones stay as they are.
pub trait Settings: Clone + Debug + Default + Send + Sync + 'static {
    const SUBSYSTEM: &'static str;
    /// The command of the CLI, for messages.
    const COMMAND: &'static str;
    const NUMBERS: &'static [&'static str];
    const SWITCHES: &'static [&'static str];

    fn value(&self, name: &str) -> Option<Value>;
    fn assign(&mut self, name: &str, value: Value);
    fn request<P: Port>(session: &mut Session<P>, request: Request<Self>) -> Result<State<Self>>;
}

macro_rules! settings {
    ($pb:ident, $subsystem:literal, $command:literal, [$($number:ident),*], [$($switch:ident),*]) => {
        impl Settings for crate::proto::$pb::Settings {
            const SUBSYSTEM: &'static str = $subsystem;
            const COMMAND: &'static str = $command;
            const NUMBERS: &'static [&'static str] = &[$(stringify!($number)),*];
            const SWITCHES: &'static [&'static str] = &[$(stringify!($switch)),*];

            fn value(&self, name: &str) -> Option<Value> {
                match name {
                    $(stringify!($number) => self.$number.map(Value::Number),)*
                    $(stringify!($switch) => self.$switch.map(Value::Switch),)*
                    _ => None,
                }
            }

            fn assign(&mut self, name: &str, value: Value) {
                match (name, value) {
                    $((stringify!($number), Value::Number(number)) => self.$number = Some(number),)*
                    $((stringify!($switch), Value::Switch(on)) => self.$switch = Some(on),)*
                    _ => unreachable!("{name} has another type"),
                }
            }

            fn request<P: Port>(
                session: &mut Session<P>,
                request: Request<Self>,
            ) -> Result<State<Self>> {
                use crate::proto::$pb as pb;
                use pb::{request::RequestType, response::ResponseType};
                let request_type = match request {
                    Request::Get => RequestType::GetSettings(pb::GetSettingsRequest {}),
                    Request::Apply { revision, values } => RequestType::Apply(pb::ApplyRequest {
                        expected_revision: Some(revision),
                        values: Some(values),
                    }),
                    Request::Discard => RequestType::Discard(pb::DiscardRequest {}),
                };
                let request = pb::Request { request_type: Some(request_type) };
                let response: pb::Response = session.call($subsystem, &request)?;
                match response.response_type {
                    Some(ResponseType::Settings(state)) => Ok(State {
                        api_version: state.api_version,
                        values: state.values.unwrap_or_default(),
                        unsaved: state.unsaved,
                        revision: state.revision,
                    }),
                    Some(ResponseType::Error(error)) => Err(device_error(error.code, &error.message)),
                    None => Err(unexpected()),
                }
            }
        }
    };
}

settings!(
    display,
    "rokibo__display",
    "display",
    [auto_off_seconds, logo_ms, battery_low, battery_good],
    [layout_us]
);

settings!(
    virtual_touchpad,
    "ihiroky__virtual_touchpad",
    "touchpad",
    [
        scroll_scale_percent,
        swipe_scale_percent,
        zoom_counts,
        start_threshold,
        min_contact_ms,
        settle_ms,
        settle_max_ms,
        coast_speed,
        coast_drop_percent,
        coast_boost_percent,
        coast_stop,
        coast_ms,
        inertia_ms
    ],
    [invert_x, invert_y, invert_zoom]
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key<S> {
    pub name: &'static str,
    settings: PhantomData<S>,
}

impl<S: Settings> Key<S> {
    pub fn all() -> Vec<Self> {
        S::NUMBERS
            .iter()
            .chain(S::SWITCHES)
            .map(|name| Key {
                name,
                settings: PhantomData,
            })
            .collect()
    }
}

impl<S: Settings> FromStr for Key<S> {
    type Err = String;

    fn from_str(text: &str) -> std::result::Result<Self, String> {
        let keys = Self::all();
        let names: Vec<_> = keys.iter().map(|key| key.name).collect();
        keys.into_iter()
            .find(|key| key.name == text)
            .ok_or_else(|| format!("設定 {text} はありません。使える設定: {}", names.join("、")))
    }
}

/// A `KEY=VALUE` argument. The device checks the range.
#[derive(Clone, Debug)]
pub struct Assignment<S> {
    pub key: Key<S>,
    value: Value,
}

impl<S: Settings> FromStr for Assignment<S> {
    type Err = String;

    fn from_str(text: &str) -> std::result::Result<Self, String> {
        let (key, value) = text
            .split_once('=')
            .ok_or("KEY=VALUE の形で指定してください。")?;
        let key: Key<S> = key.parse()?;
        let name = key.name;
        let value = if S::SWITCHES.contains(&name) {
            Value::Switch(
                value
                    .parse()
                    .map_err(|_| format!("{name} には true または false を指定してください。"))?,
            )
        } else {
            Value::Number(
                value
                    .parse()
                    .map_err(|_| format!("{name} には整数を指定してください。"))?,
            )
        };
        Ok(Assignment { key, value })
    }
}

/// Reports mistakes that do not need the device.
pub fn check<S: Settings>(assignments: &[Assignment<S>]) -> Result<()> {
    for (index, assignment) in assignments.iter().enumerate() {
        let name = assignment.key.name;
        if assignments[..index]
            .iter()
            .any(|other| other.key.name == name)
        {
            return Err(Error::usage(format!("{name} を2回指定しています。")));
        }
    }
    Ok(())
}

/// Works while the keyboard is locked.
pub fn get<S: Settings, P: Port>(session: &mut Session<P>) -> Result<State<S>> {
    S::request(session, Request::Get).map_err(|error| match error.kind {
        // Older firmware has the subsystem, but refuses all requests to it.
        Kind::Refused => Error::new(
            Kind::Refused,
            "このファームウェアでは、CLI からこの設定を扱えません。ファームウェアを更新してください。",
        ),
        _ => error,
    })
}

/// The values that `assignments` change, for `apply`.
pub fn values_of<S: Settings>(assignments: &[Assignment<S>]) -> S {
    let mut values = S::default();
    for assignment in assignments {
        values.assign(assignment.key.name, assignment.value);
    }
    values
}

/// The state after `apply`.
pub fn planned<S: Settings>(before: &State<S>, values: &S) -> State<S> {
    let mut after = before.clone();
    for key in Key::<S>::all() {
        if let Some(value) = values.value(key.name) {
            after.values.assign(key.name, value);
        }
    }
    after
}

pub fn discard<S: Settings, P: Port>(session: &mut Session<P>) -> Result<State<S>> {
    let state = S::request(session, Request::Discard)?;
    eprintln!("保存していない変更を破棄しました。");
    Ok(state)
}

/// Stores all the values if the settings are still `before`, or none of them.
pub fn apply<S: Settings, P: Port>(
    session: &mut Session<P>,
    before: &State<S>,
    values: &S,
) -> Result<State<S>> {
    let request = Request::Apply {
        revision: before.revision,
        values: values.clone(),
    };
    let command = S::COMMAND;
    let error = match S::request(session, request) {
        Err(error) if error.kind == Kind::Timeout => error,
        Err(error) if error.kind == Kind::Usage => {
            return Err(Error::usage(format!(
                "機器が値を受け付けませんでした。設定は変わっていません。範囲は rokibo {command} set --help で確認できます。"
            )));
        }
        result => return result,
    };

    // The device may have stored the values and only the response got lost.
    let unknown = || {
        Error::new(
            Kind::Unknown,
            format!(
                "{error} 設定が変わったか確認できませんでした。{command} get で確認してください。"
            ),
        )
    };
    let actual = get::<S, P>(session).map_err(|_| unknown())?;
    let stored = Key::<S>::all().into_iter().all(|key| {
        let wanted = values.value(key.name);
        wanted.is_none() || actual.values.value(key.name) == wanted
    });
    if stored && !actual.unsaved {
        Ok(actual)
    } else if actual.revision == before.revision {
        Err(Error::failed(format!("{error} 設定は変わっていません。")))
    } else {
        Err(unknown())
    }
}

/// Changes and stores all the values, or none of them.
pub fn set<S: Settings, P: Port>(
    session: &mut Session<P>,
    assignments: &[Assignment<S>],
    discard_unsaved: bool,
) -> Result<State<S>> {
    let values = values_of(assignments);
    let before = get(session)?;
    match apply(session, &before, &values) {
        // The device has found the values valid, so it is fine to discard now.
        Err(error) if error.kind == Kind::Conflict && before.unsaved && discard_unsaved => {
            let before = discard(session)?;
            apply(session, &before, &values)
        }
        result => result,
    }
}

/// Lines that can be used as arguments of `set`.
pub fn to_text<S: Settings>(state: &State<S>, keys: &[Key<S>]) -> String {
    let mut text = String::new();
    for (name, value) in values(state, keys) {
        let _ = match value {
            Value::Number(number) => writeln!(text, "{name}={number}"),
            Value::Switch(on) => writeln!(text, "{name}={on}"),
        };
    }
    text
}

pub fn to_json<S: Settings>(state: &State<S>, keys: &[Key<S>]) -> serde_json::Value {
    values(state, keys)
        .map(|(name, value)| (name.to_owned(), value.to_json()))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn values<S: Settings>(
    state: &State<S>,
    keys: &[Key<S>],
) -> impl Iterator<Item = (&'static str, Value)> {
    keys.iter()
        .filter_map(|key| Some((key.name, state.values.value(key.name)?)))
}
