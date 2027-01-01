//! Runs the commands against a simulated keyboard.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::time::Duration;

use clap::{CommandFactory, Parser};
use prost::Message;

use crate::error::Kind;
use crate::proto::trackball as pb;
use crate::proto::zmk::{core, custom, meta, studio};
use crate::session::{Deframer, Session, frame};
use crate::{Cli, Command, SetArgs};

const TRACKBALL_INDEX: u32 = 7;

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
}

impl Keyboard {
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
                                subsystems: vec![custom::CustomSubsystemInfo {
                                    index: TRACKBALL_INDEX,
                                    identifier: "rokibo__trackball".into(),
                                    ui_url: vec![],
                                }],
                            },
                        )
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
            _ => Some(Response::Meta(meta::Response {
                response_type: Some(meta::response::ResponseType::SimpleError(
                    meta::ErrorConditions::UnlockRequired.into(),
                )),
            })),
        }
    }

    fn send(&mut self, message: studio::response::Type) {
        let message = studio::Response {
            r#type: Some(message),
        };
        self.output.extend(frame(&message.encode_to_vec()));
    }
}

impl Write for &mut Keyboard {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for &byte in bytes {
            let Some(payload) = self.input.push(byte) else {
                continue;
            };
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
    assert_eq!(set_args(&["trackball.sensitivity=1"]).wait_unlock, None);
    assert_eq!(
        set_args(&["--wait-unlock", "trackball.sensitivity=1"]).wait_unlock,
        Some(60)
    );
    assert_eq!(
        set_args(&["--wait-unlock=5", "trackball.sensitivity=1"]).wait_unlock,
        Some(5)
    );
}

#[test]
fn reads_the_device() {
    let mut keyboard = Keyboard::new();
    let mut session = Session::open(&mut keyboard).unwrap();
    assert_eq!(session.device_name().unwrap(), "rokibo");
    assert!(!session.locked().unwrap());
    assert_eq!(session.subsystems(), ["rokibo__trackball"]);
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
