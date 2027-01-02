//! Settings of the trackball sensor. The half that has the sensor stores them.

use std::fmt::Write;
use std::str::FromStr;

use crate::error::{Error, Kind, Result, device_error};
use crate::proto::pmw3610 as pb;
use crate::session::{Port, Session, unexpected};
use pb::request::RequestType;
use pb::response::ResponseType;

pub const SUBSYSTEM: &str = "cormoran__pmw3610";
/// Asks this device and all connected halves.
const ALL_SOURCES: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Cpi,
    ReportInterval,
    RunDownshift,
    Rest1Downshift,
    Rest2Downshift,
    Rest1Sample,
    Rest2Sample,
    Rest3Sample,
    ForceAwake,
}

impl Key {
    pub const ALL: [Key; 9] = [
        Key::Cpi,
        Key::ReportInterval,
        Key::RunDownshift,
        Key::Rest1Downshift,
        Key::Rest2Downshift,
        Key::Rest1Sample,
        Key::Rest2Sample,
        Key::Rest3Sample,
        Key::ForceAwake,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Key::Cpi => "cpi",
            Key::ReportInterval => "report_interval_min_ms",
            Key::RunDownshift => "run_downshift_ms",
            Key::Rest1Downshift => "rest1_downshift_ms",
            Key::Rest2Downshift => "rest2_downshift_ms",
            Key::Rest1Sample => "rest1_sample_ms",
            Key::Rest2Sample => "rest2_sample_ms",
            Key::Rest3Sample => "rest3_sample_ms",
            Key::ForceAwake => "force_awake",
        }
    }
}

impl FromStr for Key {
    type Err = String;

    fn from_str(text: &str) -> std::result::Result<Self, String> {
        Key::ALL
            .into_iter()
            .find(|key| key.name() == text)
            .ok_or_else(|| {
                let names = Key::ALL.map(Key::name).join("、");
                format!("設定 {text} はありません。使える設定: {names}")
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value {
    Number(u32),
    Switch(bool),
}

impl Value {
    pub fn to_json(self) -> serde_json::Value {
        match self {
            Value::Number(number) => number.into(),
            Value::Switch(on) => on.into(),
        }
    }
}

/// A `KEY=VALUE` argument. The device checks the range, which depends on other settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Assignment {
    key: Key,
    value: Value,
}

impl Assignment {
    pub fn key(&self) -> Key {
        self.key
    }
}

impl FromStr for Assignment {
    type Err = String;

    fn from_str(text: &str) -> std::result::Result<Self, String> {
        let (key, value) = text
            .split_once('=')
            .ok_or("KEY=VALUE の形で指定してください。")?;
        let key: Key = key.parse()?;
        let value = if key == Key::ForceAwake {
            Value::Switch(value.parse().map_err(|_| {
                format!("{} には true または false を指定してください。", key.name())
            })?)
        } else {
            Value::Number(
                value
                    .parse()
                    .map_err(|_| format!("{} には整数を指定してください。", key.name()))?,
            )
        };
        Ok(Assignment { key, value })
    }
}

fn value(settings: &pb::SensorSettings, key: Key) -> Option<Value> {
    match key {
        Key::Cpi => settings.cpi.map(Value::Number),
        Key::ReportInterval => settings.report_interval_min_ms.map(Value::Number),
        Key::RunDownshift => settings.run_downshift_ms.map(Value::Number),
        Key::Rest1Downshift => settings.rest1_downshift_ms.map(Value::Number),
        Key::Rest2Downshift => settings.rest2_downshift_ms.map(Value::Number),
        Key::Rest1Sample => settings.rest1_sample_ms.map(Value::Number),
        Key::Rest2Sample => settings.rest2_sample_ms.map(Value::Number),
        Key::Rest3Sample => settings.rest3_sample_ms.map(Value::Number),
        Key::ForceAwake => settings.force_awake.map(Value::Switch),
    }
}

fn assign(settings: &mut pb::SensorSettings, assignment: &Assignment) {
    let number = match assignment.value {
        Value::Switch(on) => {
            settings.force_awake = Some(on);
            return;
        }
        Value::Number(number) => Some(number),
    };
    match assignment.key {
        Key::Cpi => settings.cpi = number,
        Key::ReportInterval => settings.report_interval_min_ms = number,
        Key::RunDownshift => settings.run_downshift_ms = number,
        Key::Rest1Downshift => settings.rest1_downshift_ms = number,
        Key::Rest2Downshift => settings.rest2_downshift_ms = number,
        Key::Rest1Sample => settings.rest1_sample_ms = number,
        Key::Rest2Sample => settings.rest2_sample_ms = number,
        Key::Rest3Sample => settings.rest3_sample_ms = number,
        Key::ForceAwake => unreachable!("its value is a switch"),
    }
}

pub fn settings_of(assignments: &[Assignment]) -> pb::SensorSettings {
    let mut settings = pb::SensorSettings::default();
    for assignment in assignments {
        assign(&mut settings, assignment);
    }
    settings
}

/// The state after `Sensor::apply`.
pub fn planned(before: &pb::SettingsState, assignments: &[Assignment]) -> pb::SettingsState {
    let mut after = before.clone();
    let values = after.values.get_or_insert_default();
    for assignment in assignments {
        assign(values, assignment);
    }
    after
}

/// Sends a request and waits for the answer of the half that handles it.
fn request<P: Port>(session: &mut Session<P>, request_type: RequestType) -> Result<ResponseType> {
    let request = pb::Request {
        request_type: Some(request_type),
    };
    let response: pb::Response = session.call(SUBSYSTEM, &request)?;
    let response = match response.response_type {
        Some(ResponseType::Deferred(deferred)) => {
            peripheral_response(session, deferred.request_id)?.1
        }
        response => response.ok_or_else(unexpected)?,
    };
    match response {
        ResponseType::Error(error) => Err(device_error(error.code, &error.message)),
        response => Ok(response),
    }
}

fn peripheral_response<P: Port>(
    session: &mut Session<P>,
    request_id: u32,
) -> Result<(u32, ResponseType)> {
    session.notification(
        SUBSYSTEM,
        |notification: pb::Notification| match notification.notification_type? {
            pb::notification::NotificationType::PeripheralResponse(answer)
                if answer.request_id == request_id =>
            {
                Some((answer.source, answer.response?.response_type?))
            }
            _ => None,
        },
    )
}

/// Where the sensor is.
#[derive(Clone, Copy, Debug)]
pub struct Sensor {
    source: u32,
    device_index: u32,
}

impl Sensor {
    /// Needs an unlocked keyboard.
    pub fn find<P: Port>(session: &mut Session<P>) -> Result<Self> {
        let get_info = RequestType::GetInfo(pb::GetInfoRequest {
            source: ALL_SOURCES,
        });
        let ResponseType::GetInfo(mut info) = request(session, get_info)? else {
            return Err(unexpected());
        };
        let mut source = 0;
        if info.devices.is_empty() {
            if info.relay_request_id == 0 {
                return Err(Error::failed(
                    "右側が接続されていません。電源を入れてから、もう一度実行してください。",
                ));
            }
            let answer =
                peripheral_response(session, info.relay_request_id).map_err(|error| match error
                    .kind
                {
                    Kind::Timeout => Error::failed(
                        "右側から応答がありません。電源が入っているか確認してください。",
                    ),
                    _ => error,
                })?;
            source = answer.0;
            info = match answer.1 {
                ResponseType::GetInfo(info) => info,
                ResponseType::Error(error) => {
                    return Err(device_error(error.code, &error.message));
                }
                _ => return Err(unexpected()),
            };
        }
        let device = info.devices.first();
        let device = device.ok_or_else(|| Error::failed("センサーが見つかりません。"))?;
        // A dongle answers 0 for itself, and drops the version of the half if it is outdated.
        if info.api_version == 0 {
            return Err(Error::failed(
                "このファームウェアでは、CLI からセンサーの設定を扱えません。ドングルと右側の両方のファームウェアを更新してください。",
            ));
        }
        Ok(Self {
            source,
            device_index: device.device_index,
        })
    }

    pub fn get<P: Port>(self, session: &mut Session<P>) -> Result<pb::SettingsState> {
        settings(request(
            session,
            RequestType::GetSettings(pb::GetSettingsRequest {
                source: self.source,
                device_index: self.device_index,
            }),
        )?)
    }

    pub fn discard<P: Port>(self, session: &mut Session<P>) -> Result<pb::SettingsState> {
        let state = settings(request(
            session,
            RequestType::Discard(pb::DiscardRequest {
                source: self.source,
                device_index: self.device_index,
            }),
        )?)?;
        eprintln!("保存していない変更を破棄しました。");
        Ok(state)
    }

    /// Stores all the values if the settings are still `before`, or none of them.
    pub fn apply<P: Port>(
        self,
        session: &mut Session<P>,
        before: &pb::SettingsState,
        values: pb::SensorSettings,
    ) -> Result<pb::SettingsState> {
        let apply = pb::ApplyRequest {
            source: self.source,
            device_index: self.device_index,
            expected_revision: Some(before.revision),
            values: Some(values),
        };
        let error = match request(session, RequestType::Apply(apply)) {
            Err(error) if error.kind == Kind::Timeout => error,
            Err(error) if error.kind == Kind::Usage => {
                return Err(Error::usage(
                    "機器が値を受け付けませんでした。設定は変わっていません。範囲は rokibo sensor set --help で確認できます。",
                ));
            }
            result => return settings(result?),
        };

        // The device may have stored the values and only the response got lost.
        let unknown = || {
            Error::new(
                Kind::Unknown,
                format!(
                    "{error} 設定が変わったか確認できませんでした。sensor get で確認してください。"
                ),
            )
        };
        let actual = self.get(session).map_err(|_| unknown())?;
        let stored = Key::ALL.into_iter().all(|key| {
            let wanted = value(&values, key);
            wanted.is_none() || actual.values.and_then(|actual| value(&actual, key)) == wanted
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
    pub fn set<P: Port>(
        self,
        session: &mut Session<P>,
        assignments: &[Assignment],
        discard_unsaved: bool,
    ) -> Result<pb::SettingsState> {
        let values = settings_of(assignments);
        let before = self.get(session)?;
        match self.apply(session, &before, values) {
            // The device has found the values valid, so it is fine to discard now.
            Err(error) if error.kind == Kind::Conflict && before.unsaved && discard_unsaved => {
                let before = self.discard(session)?;
                self.apply(session, &before, values)
            }
            result => result,
        }
    }
}

fn settings(response: ResponseType) -> Result<pb::SettingsState> {
    match response {
        ResponseType::Settings(state) => Ok(state),
        _ => Err(unexpected()),
    }
}

/// Reports mistakes that do not need the device.
pub fn check(assignments: &[Assignment]) -> Result<()> {
    for (index, assignment) in assignments.iter().enumerate() {
        if assignments[..index]
            .iter()
            .any(|other| other.key == assignment.key)
        {
            return Err(Error::usage(format!(
                "{} を2回指定しています。",
                assignment.key.name()
            )));
        }
    }
    Ok(())
}

/// Lines in the form that `set` accepts.
pub fn to_text(state: &pb::SettingsState, keys: &[Key]) -> String {
    let mut text = String::new();
    for (key, value) in values(state, keys) {
        let _ = match value {
            Value::Number(number) => writeln!(text, "{}={number}", key.name()),
            Value::Switch(on) => writeln!(text, "{}={on}", key.name()),
        };
    }
    text
}

pub fn to_json(state: &pb::SettingsState, keys: &[Key]) -> serde_json::Value {
    values(state, keys)
        .map(|(key, value)| (key.name().to_owned(), value.to_json()))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn values(state: &pb::SettingsState, keys: &[Key]) -> impl Iterator<Item = (Key, Value)> {
    let settings = state.values.unwrap_or_default();
    keys.iter()
        .filter_map(move |&key| Some((key, value(&settings, key)?)))
}
