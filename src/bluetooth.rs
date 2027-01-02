//! The Bluetooth profiles and the output priority, which ZMK itself stores.

use serde_json::{Value, json};

use crate::error::{Error, Kind, Result, device_error};
use crate::proto::ble_management as pb;
use crate::session::{Port, Session};
use pb::request::RequestType;
use pb::response::ResponseType;

pub const SUBSYSTEM: &str = "cormoran_ble";
/// In bytes of UTF-8.
const NAME_LIMIT: usize = 31;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Output {
    Usb,
    Ble,
}

impl Output {
    pub fn name(self) -> &'static str {
        match self {
            Output::Usb => "usb",
            Output::Ble => "ble",
        }
    }
}

pub fn check_name(name: &str) -> Result<()> {
    if name.len() > NAME_LIMIT {
        return Err(Error::usage(format!(
            "名前は UTF-8 で{NAME_LIMIT}バイト以内にしてください（日本語は約10文字）。"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(Error::usage("名前に改行などの制御文字は使えません。"));
    }
    Ok(())
}

fn call<P: Port>(session: &mut Session<P>, request_type: RequestType) -> Result<ResponseType> {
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

fn unexpected() -> Error {
    Error::failed("機器から想定外の応答が返りました。")
}

pub fn profiles<P: Port>(session: &mut Session<P>) -> Result<Vec<pb::ProfileInfo>> {
    match call(session, RequestType::GetProfiles(pb::GetProfilesRequest {}))? {
        ResponseType::GetProfiles(response) => Ok(response.profiles),
        _ => Err(unexpected()),
    }
}

pub fn profile<P: Port>(session: &mut Session<P>, index: u32) -> Result<pb::ProfileInfo> {
    let profiles = profiles(session)?;
    let count = profiles.len();
    profiles
        .into_iter()
        .find(|profile| profile.index == index)
        .ok_or_else(|| {
            Error::usage(match count {
                0 => "このキーボードに Bluetooth のプロファイルはありません。".to_owned(),
                _ => format!("プロファイルは0〜{}で指定してください。", count - 1),
            })
        })
}

pub fn paired_profile<P: Port>(session: &mut Session<P>, index: u32) -> Result<pb::ProfileInfo> {
    let profile = profile(session, index)?;
    if profile.is_open {
        return Err(Error::usage(format!(
            "プロファイル {index} はペアリングされていません。"
        )));
    }
    Ok(profile)
}

pub fn output<P: Port>(session: &mut Session<P>) -> Result<Output> {
    let request = RequestType::GetOutputPriority(pb::GetOutputPriorityRequest {});
    match call(session, request)? {
        ResponseType::GetOutputPriority(response) => {
            Ok(if response.priority == pb::OutputPriority::Usb as i32 {
                Output::Usb
            } else {
                Output::Ble
            })
        }
        _ => Err(unexpected()),
    }
}

/// Sends a change. The response is enough to know that it worked: after it, the keyboard may no
/// longer answer on this connection. Without one, `reached` tells whether it has happened anyway.
fn change<P: Port>(
    session: &mut Session<P>,
    request: RequestType,
    reached: impl FnOnce(&mut Session<P>) -> Result<bool>,
) -> Result<()> {
    let success = match call(session, request) {
        Ok(ResponseType::SetProfileName(response)) => response.success,
        Ok(ResponseType::SwitchProfile(response)) => response.success,
        Ok(ResponseType::UnpairProfile(response)) => response.success,
        Ok(ResponseType::SetOutputPriority(response)) => response.success,
        Ok(_) => return Err(unexpected()),
        Err(error) if error.kind == Kind::Timeout => {
            if reached(session).unwrap_or(false) {
                return Ok(());
            }
            return Err(Error::new(
                Kind::Unknown,
                "応答がないため、変更されたか確認できません。入力先が変わって通信できなくなった場合は、USB を挿し直してください。",
            ));
        }
        Err(error) => return Err(error),
    };
    if success {
        Ok(())
    } else {
        Err(Error::failed("機器が変更を拒否しました。"))
    }
}

pub fn select<P: Port>(session: &mut Session<P>, index: u32) -> Result<pb::ProfileInfo> {
    let mut target = profile(session, index)?;
    if !target.is_active {
        let request = RequestType::SwitchProfile(pb::SwitchProfileRequest { index });
        change(session, request, |session| {
            Ok(profile(session, index)?.is_active)
        })?;
        target.is_active = true;
    }
    Ok(target)
}

/// An empty name deletes the stored one.
pub fn rename<P: Port>(
    session: &mut Session<P>,
    index: u32,
    name: &str,
) -> Result<pb::ProfileInfo> {
    let mut target = paired_profile(session, index)?;
    if target.name != name {
        let request = RequestType::SetProfileName(pb::SetProfileNameRequest {
            index,
            name: name.to_owned(),
        });
        change(session, request, |session| {
            Ok(profile(session, index)?.name == name)
        })?;
        target.name = name.to_owned();
    }
    Ok(target)
}

/// Unpairs the host at `address`, which is the one the user was shown.
pub fn unpair<P: Port>(session: &mut Session<P>, index: u32, address: &str) -> Result<()> {
    if paired_profile(session, index)?.address != address {
        return Err(Error::new(
            Kind::Conflict,
            "ペアリングの相手が変わったため、中止しました。もう一度実行してください。",
        ));
    }
    let request = RequestType::UnpairProfile(pb::UnpairProfileRequest { index });
    change(session, request, |session| {
        Ok(profile(session, index)?.is_open)
    })
}

pub fn set_output<P: Port>(session: &mut Session<P>, wanted: Output) -> Result<()> {
    if output(session)? == wanted {
        return Ok(());
    }
    let priority = match wanted {
        Output::Usb => pb::OutputPriority::Usb,
        Output::Ble => pb::OutputPriority::Ble,
    };
    let request = RequestType::SetOutputPriority(pb::SetOutputPriorityRequest {
        priority: priority.into(),
    });
    change(session, request, |session| Ok(output(session)? == wanted))
}

pub fn to_text(profile: &pb::ProfileInfo) -> String {
    let active = if profile.is_active { '*' } else { ' ' };
    let state = match (profile.is_open, profile.is_connected) {
        (true, _) => return format!("{active} {}  未ペアリング", profile.index),
        (false, true) => "接続中",
        (false, false) => "未接続",
    };
    let line = format!(
        "{active} {}  {state}  {}  {}",
        profile.index, profile.address, profile.name
    );
    line.trim_end().to_owned()
}

pub fn to_json(profile: &pb::ProfileInfo) -> Value {
    json!({
        "index": profile.index,
        "name": profile.name,
        "active": profile.is_active,
        "paired": !profile.is_open,
        "connected": profile.is_connected,
        "address": (!profile.is_open).then_some(&profile.address),
    })
}
