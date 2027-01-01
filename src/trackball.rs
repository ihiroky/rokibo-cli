//! Settings of the `rokibo__trackball` subsystem.

use std::fmt;
use std::str::FromStr;

use crate::error::{Error, Kind, Result};
use crate::proto::trackball as pb;
use crate::session::{Port, Session, unexpected};
use pb::request::RequestType;

pub const SUBSYSTEM: &str = "rokibo__trackball";
const MAX_NUMERATOR: u64 = 65535;
const MAX_DENOMINATOR: u64 = 10000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Sensitivity,
    ScrollScale,
    ScrollLayers,
}

impl Key {
    pub const ALL: [Key; 3] = [Key::Sensitivity, Key::ScrollScale, Key::ScrollLayers];

    pub fn name(self) -> &'static str {
        match self {
            Key::Sensitivity => "trackball.sensitivity",
            Key::ScrollScale => "trackball.scroll_scale",
            Key::ScrollLayers => "trackball.scroll_layers",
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

/// A `KEY=VALUE` argument.
#[derive(Clone, Debug, PartialEq)]
pub enum Assignment {
    Sensitivity(pb::Ratio),
    ScrollScale(pb::Ratio),
    ScrollLayers(u32),
}

impl Assignment {
    pub fn key(&self) -> Key {
        match self {
            Assignment::Sensitivity(_) => Key::Sensitivity,
            Assignment::ScrollScale(_) => Key::ScrollScale,
            Assignment::ScrollLayers(_) => Key::ScrollLayers,
        }
    }
}

impl FromStr for Assignment {
    type Err = String;

    fn from_str(text: &str) -> std::result::Result<Self, String> {
        let (key, value) = text
            .split_once('=')
            .ok_or("KEY=VALUE の形で指定してください。")?;
        Ok(match key.parse()? {
            Key::Sensitivity => Assignment::Sensitivity(parse_ratio(value)?),
            Key::ScrollScale => Assignment::ScrollScale(parse_ratio(value)?),
            Key::ScrollLayers => Assignment::ScrollLayers(parse_layers(value)?),
        })
    }
}

/// Accepts a decimal such as `1.5` or a ratio such as `3/2`.
fn parse_ratio(text: &str) -> std::result::Result<pb::Ratio, String> {
    let digits = |part: &str| -> Option<u64> {
        (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| part.parse().ok())?
    };
    let parsed = if let Some((numerator, denominator)) = text.split_once('/') {
        digits(numerator).zip(digits(denominator))
    } else {
        let (whole, fraction) = text.split_once('.').unwrap_or((text, "0"));
        let fraction = match fraction.trim_end_matches('0') {
            "" if !fraction.is_empty() => "0",
            trimmed => trimmed,
        };
        10u64.checked_pow(fraction.len() as u32).and_then(|scale| {
            let whole = digits(whole)?.checked_mul(scale)?;
            Some((whole.checked_add(digits(fraction)?)?, scale))
        })
    };
    let (numerator, denominator) = parsed.ok_or_else(|| {
        format!("{text} は倍率として読めません。1.5 や 3/2 のように指定してください。")
    })?;
    let divisor = gcd(numerator, denominator).max(1);
    let (numerator, denominator) = (numerator / divisor, denominator / divisor);
    if !(1..=MAX_NUMERATOR).contains(&numerator) || !(1..=MAX_DENOMINATOR).contains(&denominator) {
        return Err(format!(
            "倍率 {text} は範囲外です。約分した分子は 1〜{MAX_NUMERATOR}、分母は 1〜{MAX_DENOMINATOR} にしてください。"
        ));
    }
    Ok(pb::Ratio {
        numerator: numerator as u32,
        denominator: denominator as u32,
    })
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// Accepts layer IDs such as `5,6`, or `none`.
fn parse_layers(text: &str) -> std::result::Result<u32, String> {
    if text == "none" {
        return Ok(0);
    }
    text.split(',').try_fold(0, |mask, layer| {
        layer
            .trim()
            .parse()
            .ok()
            .and_then(|id| 1u32.checked_shl(id))
            .map(|bit| mask | bit)
            .ok_or_else(|| {
                format!("レイヤー {layer} は指定できません。0〜31 の番号を 5,6 のように並べるか、none を指定してください。")
            })
    })
}

fn format_ratio(ratio: &pb::Ratio) -> String {
    let (numerator, denominator) = (u64::from(ratio.numerator), u64::from(ratio.denominator));
    // Print a decimal only if it reads back as the same ratio.
    let scaled = numerator * 10000;
    if denominator == 0 || scaled % denominator != 0 {
        return format!("{numerator}/{denominator}");
    }
    let value = scaled / denominator;
    let text = format!("{}.{:04}", value / 10000, value % 10000);
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn layer_ids(mask: u32) -> impl Iterator<Item = u32> {
    (0..32).filter(move |layer| mask & (1 << layer) != 0)
}

fn format_layers(mask: u32) -> String {
    if mask == 0 {
        return "none".to_owned();
    }
    let layers: Vec<_> = layer_ids(mask).map(|layer| layer.to_string()).collect();
    layers.join(",")
}

/// Displayed in the form that `set` accepts.
pub enum Value {
    Ratio(pb::Ratio),
    Layers(u32),
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&match self {
            Value::Ratio(ratio) => format_ratio(ratio),
            Value::Layers(mask) => format_layers(*mask),
        })
    }
}

impl Value {
    /// A number, rounded for ratios such as 1/3, or an array of layer IDs.
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Value::Ratio(ratio) if ratio.numerator % ratio.denominator.max(1) == 0 => {
                (ratio.numerator / ratio.denominator.max(1)).into()
            }
            Value::Ratio(ratio) => {
                (f64::from(ratio.numerator) / f64::from(ratio.denominator)).into()
            }
            Value::Layers(mask) => layer_ids(*mask).collect(),
        }
    }
}

/// `None` if the firmware does not report the setting.
pub fn value(info: &pb::Info, key: Key) -> Option<Value> {
    let config = info.config.as_ref()?;
    match key {
        Key::Sensitivity => config.pointer_scale.map(Value::Ratio),
        Key::ScrollScale => config.scroll_scale.map(Value::Ratio),
        Key::ScrollLayers => Some(Value::Layers(config.scroll_layers)),
    }
}

fn request<P: Port>(session: &mut Session<P>, request_type: RequestType) -> Result<pb::Info> {
    let request = pb::Request {
        request_type: Some(request_type),
    };
    let response: pb::Response = session.call(SUBSYSTEM, &request)?;
    match response.response_type {
        Some(pb::response::ResponseType::Info(info)) => Ok(info),
        Some(pb::response::ResponseType::Error(error)) => Err(device_error(&error)),
        None => Err(unexpected()),
    }
}

fn device_error(error: &pb::ErrorResponse) -> Error {
    use pb::ErrorCode as Code;
    match error.code() {
        Code::Locked => Error::locked(),
        Code::InvalidArgument => {
            Error::usage("機器が値を受け付けませんでした。設定は変わっていません。")
        }
        Code::Conflict => Error::new(
            Kind::Conflict,
            "読み取り後に設定が変わったため、中止しました。もう一度実行してください。",
        ),
        Code::UnsavedChanges => Error::new(
            Kind::Conflict,
            "保存していない変更が機器に残っています。変更したアプリで保存するか、--discard-unsaved を付けて破棄してください。",
        ),
        Code::Unsupported => {
            Error::failed("このファームウェアは、指定した設定の変更に対応していません。")
        }
        Code::StorageFailed => Error::failed("機器が保存に失敗しました。設定は元の値のままです。"),
        Code::StateUnknown => Error::new(
            Kind::Unknown,
            "保存に失敗し、一部の設定だけが変わった可能性があります。get で確認し、必要ならキーボードを再起動してください。",
        ),
        _ => Error::failed(format!("機器が操作を拒否しました: {}", error.message)),
    }
}

pub fn get<P: Port>(session: &mut Session<P>) -> Result<pb::Info> {
    request(session, RequestType::GetInfo(pb::GetInfoRequest {}))
}

/// Drops changes that are not saved, including settings this command does not show.
pub fn discard<P: Port>(session: &mut Session<P>) -> Result<pb::Info> {
    request(session, RequestType::Discard(pb::DiscardRequest {}))
}

/// Checks what can be checked without changing anything.
pub fn check(info: &pb::Info, assignments: &[Assignment]) -> Result<()> {
    if info.api_version == 0 {
        return Err(Error::failed(
            "このファームウェアでは、CLI から設定を変更できません。ファームウェアを更新してください。",
        ));
    }
    for (index, assignment) in assignments.iter().enumerate() {
        let key = assignment.key();
        if assignments[..index].iter().any(|other| other.key() == key) {
            return Err(Error::usage(format!(
                "{} を2回指定しています。",
                key.name()
            )));
        }
        if value(info, key).is_none() {
            return Err(Error::failed(format!(
                "このファームウェアは {} に対応していません。",
                key.name()
            )));
        }
        if let Assignment::ScrollLayers(mask) = assignment
            && info.layer_count < 32
            && mask >> info.layer_count != 0
        {
            return Err(Error::usage(format!(
                "レイヤーは 0〜{} の番号で指定してください。",
                info.layer_count.saturating_sub(1)
            )));
        }
    }
    Ok(())
}

/// Changes and stores all the values, or none of them.
pub fn set<P: Port>(
    session: &mut Session<P>,
    info: &pb::Info,
    assignments: &[Assignment],
) -> Result<pb::Info> {
    let mut apply = pb::ApplyRequest {
        expected_revision: Some(info.revision),
        ..Default::default()
    };
    for assignment in assignments {
        match assignment {
            Assignment::Sensitivity(ratio) => apply.pointer_scale = Some(*ratio),
            Assignment::ScrollScale(ratio) => apply.scroll_scale = Some(*ratio),
            Assignment::ScrollLayers(mask) => apply.scroll_layers = Some(*mask),
        }
    }
    let error = match request(session, RequestType::Apply(apply)) {
        Err(error) if error.kind == Kind::Timeout => error,
        result => return result,
    };

    // The device may have stored the values and only the response got lost.
    let unknown = |reason: String| {
        Error::new(
            Kind::Unknown,
            format!("{reason} 設定が変わったか確認できませんでした。get で確認してください。"),
        )
    };
    let actual = get(session).map_err(|_| unknown(error.to_string()))?;
    if assignments
        .iter()
        .all(|assignment| holds(&actual, assignment))
    {
        Ok(actual)
    } else if actual.revision == info.revision {
        Err(Error::failed(format!("{error} 設定は変わっていません。")))
    } else {
        Err(unknown(error.to_string()))
    }
}

fn holds(info: &pb::Info, assignment: &Assignment) -> bool {
    let Some(config) = &info.config else {
        return false;
    };
    match assignment {
        Assignment::Sensitivity(ratio) => config.pointer_scale.as_ref() == Some(ratio),
        Assignment::ScrollScale(ratio) => config.scroll_scale.as_ref() == Some(ratio),
        Assignment::ScrollLayers(mask) => config.scroll_layers == *mask,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ratio(numerator: u32, denominator: u32) -> pb::Ratio {
        pb::Ratio {
            numerator,
            denominator,
        }
    }

    #[test]
    fn reads_ratios_without_rounding() {
        for (text, expected) in [
            ("1", ratio(1, 1)),
            ("1.0", ratio(1, 1)),
            ("1.50", ratio(3, 2)),
            ("1.51", ratio(151, 100)),
            ("0.0001", ratio(1, 10000)),
            ("65535", ratio(65535, 1)),
            ("150/100", ratio(3, 2)),
            ("1/3", ratio(1, 3)),
        ] {
            assert_eq!(parse_ratio(text), Ok(expected), "{text}");
        }
        for text in [
            "",
            "0",
            "0.0",
            "-1",
            "+1",
            "1.",
            ".5",
            "1e3",
            "1/0",
            "0/1",
            "1/2/3",
            "abc",
            "65536",
            "0.00001",
            "99999999999999999999",
            "0.0000000000000000000001",
        ] {
            assert!(parse_ratio(text).is_err(), "{text}");
        }
    }

    #[test]
    fn printed_values_read_back_the_same() {
        for (value, text) in [
            (ratio(1, 1), "1"),
            (ratio(3, 2), "1.5"),
            (ratio(10, 1), "10"),
            (ratio(1, 3), "1/3"),
            (ratio(1, 10000), "0.0001"),
            (ratio(65535, 10000), "6.5535"),
        ] {
            assert_eq!(format_ratio(&value), text);
            let parsed = parse_ratio(text).unwrap();
            assert_eq!(
                parsed.numerator * value.denominator,
                value.numerator * parsed.denominator
            );
        }
        for (mask, text) in [(0, "none"), (64, "6"), (0x8000_0001, "0,31")] {
            assert_eq!(format_layers(mask), text);
            assert_eq!(parse_layers(text), Ok(mask));
        }
        for text in ["", "32", "-1", "1,,2", "None"] {
            assert!(parse_layers(text).is_err(), "{text}");
        }
    }
}
