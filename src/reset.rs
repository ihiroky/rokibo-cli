//! Resets the settings with ZMK's own request, which every module takes part in.

use std::time::{Duration, Instant};

use crate::error::{Error, Kind, Result};
use crate::sensor::Sensor;
use crate::session::{Port, Session};
use crate::trackball;

/// Since this version, the defaults take effect without a restart.
const API_VERSION: u32 = 2;
const POLL_INTERVAL: Duration = Duration::from_millis(300);

/// Reports older firmware, which needs no unlocking.
pub fn check<P: Port>(session: &mut Session<P>) -> Result<()> {
    if trackball::get(session)?.api_version < API_VERSION {
        return Err(Error::failed(
            "このファームウェアの設定は CLI から初期化できません。ファームウェアを更新してください。何も変更していません。",
        ));
    }
    Ok(())
}

/// Needs an unlocked keyboard.
pub fn reset<P: Port>(session: &mut Session<P>) -> Result<()> {
    // A dongle reports success even if the other half, which stores the sensor settings, is away.
    let sensor = Sensor::find(session)
        .map_err(|error| Error::new(error.kind, format!("{error} 何も変更していません。")))?;

    match session.reset_settings() {
        Ok(true) => {}
        Ok(false) => {
            return Err(Error::new(
                Kind::Unknown,
                "機器が初期化を完了できませんでした。一部の設定だけが初期値に戻った可能性があります。もう一度実行してください。",
            ));
        }
        Err(error) if error.kind == Kind::Locked => return Err(error),
        Err(error) => {
            return Err(Error::new(
                Kind::Unknown,
                format!(
                    "{error} 初期化されたか確認できませんでした。現在の設定を確認し、必要ならもう一度実行してください。"
                ),
            ));
        }
    }

    // The dongle does not wait for the other half.
    if !sensor_is_reset(session, sensor) {
        return Err(Error::new(
            Kind::Unknown,
            "接続先の設定は初期化しましたが、センサーの設定が初期値に戻ったか確認できませんでした。右側の電源と接続を確かめて、もう一度実行してください。",
        ));
    }
    Ok(())
}

fn sensor_is_reset<P: Port>(session: &mut Session<P>, sensor: Sensor) -> bool {
    let deadline = Instant::now() + session.timeout;
    loop {
        if let Ok(state) = sensor.get(session)
            && !state.unsaved
            && state.values.is_some()
            && state.values == state.defaults
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL.min(session.timeout / 10));
    }
}
