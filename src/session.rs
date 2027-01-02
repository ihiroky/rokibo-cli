//! ZMK Studio RPC over a byte stream.

use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::time::{Duration, Instant};

use prost::Message;

use crate::error::{Error, Kind, Result};
use crate::proto::zmk::{behaviors, core, custom, keymap, meta, studio};
use studio::request::Subsystem as Request;
use studio::request_response::Subsystem as Response;

const START: u8 = 0xab;
const ESCAPE: u8 = 0xac;
const END: u8 = 0xad;
const FRAME_LIMIT: usize = 64 * 1024;

pub trait Port: Read + Write {}
impl<T: Read + Write + ?Sized> Port for T {}

pub fn frame(payload: &[u8]) -> Vec<u8> {
    let mut framed = vec![START];
    for &byte in payload {
        if matches!(byte, START | ESCAPE | END) {
            framed.push(ESCAPE);
        }
        framed.push(byte);
    }
    framed.push(END);
    framed
}

#[derive(Default)]
pub struct Deframer {
    frame: Option<Vec<u8>>,
    escaped: bool,
}

impl Deframer {
    /// Returns the payload if this byte completes a frame.
    pub fn push(&mut self, byte: u8) -> Option<Vec<u8>> {
        if !self.escaped && byte == START {
            self.frame = Some(Vec::new());
            return None;
        }
        let frame = self.frame.as_mut()?;
        match byte {
            END if !self.escaped => return self.frame.take(),
            ESCAPE if !self.escaped => self.escaped = true,
            _ => {
                self.escaped = false;
                frame.push(byte);
                if frame.len() > FRAME_LIMIT {
                    self.frame = None;
                }
            }
        }
        None
    }
}

pub struct Session<P: Port> {
    port: P,
    deframer: Deframer,
    next_id: u32,
    /// Subsystem numbers depend on the firmware build, so look them up by name.
    subsystems: HashMap<String, u32>,
    /// Notifications since the last request.
    notifications: VecDeque<custom::CustomNotification>,
    pub timeout: Duration,
    /// Erasing the flash takes longer than other requests: about 25 seconds were measured.
    pub reset_timeout: Duration,
    /// Storing many keys for the first time takes longer, too.
    pub save_timeout: Duration,
}

impl<P: Port> Session<P> {
    pub fn open(port: P) -> Result<Self> {
        let mut session = Self {
            port,
            deframer: Deframer::default(),
            next_id: 0,
            subsystems: HashMap::new(),
            notifications: VecDeque::new(),
            timeout: Duration::from_secs(6),
            reset_timeout: Duration::from_secs(60),
            save_timeout: Duration::from_secs(60),
        };
        use custom::{request::RequestType, response::ResponseType};
        let list = RequestType::ListCustomSubsystems(custom::ListCustomSubsystemRequest {});
        match session.custom(list)? {
            ResponseType::ListCustomSubsystems(list) => {
                session.subsystems = list
                    .subsystems
                    .into_iter()
                    .map(|subsystem| (subsystem.identifier, subsystem.index))
                    .collect();
                Ok(session)
            }
            _ => Err(unexpected()),
        }
    }

    pub fn subsystems(&self) -> Vec<&str> {
        let mut names: Vec<_> = self.subsystems.keys().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    pub fn has(&self, subsystem: &str) -> bool {
        self.subsystems.contains_key(subsystem)
    }

    pub fn device_name(&mut self) -> Result<String> {
        match self.core(core::request::RequestType::GetDeviceInfo(true))? {
            core::response::ResponseType::GetDeviceInfo(info) => Ok(info.name),
            _ => Err(unexpected()),
        }
    }

    pub fn locked(&mut self) -> Result<bool> {
        match self.core(core::request::RequestType::GetLockState(true))? {
            core::response::ResponseType::GetLockState(state) => {
                Ok(state == core::LockState::ZmkStudioCoreLockStateLocked as i32)
            }
            _ => Err(unexpected()),
        }
    }

    /// Erases the stored settings. Returns false if the keyboard stopped halfway.
    /// Needs an unlocked keyboard.
    pub fn reset_settings(&mut self) -> Result<bool> {
        let timeout = std::mem::replace(&mut self.timeout, self.reset_timeout);
        let response = self.core(core::request::RequestType::ResetSettings(true));
        self.timeout = timeout;
        match response? {
            core::response::ResponseType::ResetSettings(done) => Ok(done),
            _ => Err(unexpected()),
        }
    }

    pub fn behavior_ids(&mut self) -> Result<Vec<u32>> {
        match self.behaviors(behaviors::request::RequestType::ListAllBehaviors(true))? {
            behaviors::response::ResponseType::ListAllBehaviors(list) => Ok(list.behaviors),
            _ => Err(unexpected()),
        }
    }

    /// Needs an unlocked keyboard.
    pub fn behavior_details(
        &mut self,
        behavior_id: u32,
    ) -> Result<behaviors::GetBehaviorDetailsResponse> {
        let request = behaviors::GetBehaviorDetailsRequest { behavior_id };
        match self.behaviors(behaviors::request::RequestType::GetBehaviorDetails(request))? {
            behaviors::response::ResponseType::GetBehaviorDetails(details) => Ok(details),
            _ => Err(unexpected()),
        }
    }

    /// Calls a custom subsystem with its own request and response messages.
    pub fn call<Q: Message, R: Message + Default>(
        &mut self,
        subsystem: &str,
        request: &Q,
    ) -> Result<R> {
        let Some(&subsystem_index) = self.subsystems.get(subsystem) else {
            return Err(Error::failed(format!(
                "このファームウェアは {subsystem} に対応していません。"
            )));
        };
        let call = custom::CallRequest {
            subsystem_index,
            payload: request.encode_to_vec(),
        };
        match self.custom(custom::request::RequestType::Call(call))? {
            custom::response::ResponseType::Call(response) => {
                R::decode(response.payload.as_slice()).map_err(|_| malformed())
            }
            _ => Err(unexpected()),
        }
    }

    /// Waits for a notification that `select` accepts, since the last request.
    pub fn notification<N: Message + Default, T>(
        &mut self,
        subsystem: &str,
        mut select: impl FnMut(N) -> Option<T>,
    ) -> Result<T> {
        let index = self.subsystems.get(subsystem).copied();
        let deadline = Instant::now() + self.timeout;
        loop {
            while let Some(notification) = self.notifications.pop_front() {
                if Some(notification.subsystem_index) == index
                    && let Ok(message) = N::decode(notification.payload.as_slice())
                    && let Some(selected) = select(message)
                {
                    return Ok(selected);
                }
            }
            self.receive(deadline)?;
        }
    }

    fn core(
        &mut self,
        request_type: core::request::RequestType,
    ) -> Result<core::response::ResponseType> {
        match self.request(Request::Core(core::Request {
            request_type: Some(request_type),
        }))? {
            Response::Core(response) => response.response_type.ok_or_else(unexpected),
            _ => Err(unexpected()),
        }
    }

    fn behaviors(
        &mut self,
        request_type: behaviors::request::RequestType,
    ) -> Result<behaviors::response::ResponseType> {
        match self.request(Request::Behaviors(behaviors::Request {
            request_type: Some(request_type),
        }))? {
            Response::Behaviors(response) => response.response_type.ok_or_else(unexpected),
            _ => Err(unexpected()),
        }
    }

    /// Needs an unlocked keyboard.
    pub fn keymap(
        &mut self,
        request_type: keymap::request::RequestType,
    ) -> Result<keymap::response::ResponseType> {
        match self.request(Request::Keymap(keymap::Request {
            request_type: Some(request_type),
        }))? {
            Response::Keymap(response) => response.response_type.ok_or_else(unexpected),
            _ => Err(unexpected()),
        }
    }

    fn custom(
        &mut self,
        request_type: custom::request::RequestType,
    ) -> Result<custom::response::ResponseType> {
        match self.request(Request::Custom(custom::Request {
            request_type: Some(request_type),
        }))? {
            Response::Custom(response) => response.response_type.ok_or_else(unexpected),
            _ => Err(unexpected()),
        }
    }

    fn request(&mut self, subsystem: Request) -> Result<Response> {
        self.next_id += 1;
        let request = studio::Request {
            request_id: self.next_id,
            subsystem: Some(subsystem),
        };
        self.notifications.clear();
        self.port
            .write_all(&frame(&request.encode_to_vec()))
            .and_then(|()| self.port.flush())
            .map_err(disconnected)?;

        let deadline = Instant::now() + self.timeout;
        loop {
            for response in self.receive(deadline)? {
                // Skip late answers to earlier requests.
                if response.request_id == self.next_id {
                    return match response.subsystem {
                        Some(Response::Meta(meta)) => Err(simple_error(meta)),
                        Some(response) => Ok(response),
                        None => Err(unexpected()),
                    };
                }
            }
        }
    }

    /// Reads once. Keeps the notifications and returns the responses.
    fn receive(&mut self, deadline: Instant) -> Result<Vec<studio::RequestResponse>> {
        // Check on every pass, as notifications may keep arriving.
        if Instant::now() >= deadline {
            return Err(Error::new(
                Kind::Timeout,
                "機器からの応答がタイムアウトしました。",
            ));
        }
        let mut buffer = [0; 1024];
        let size = match self.port.read(&mut buffer) {
            Ok(0) => return Err(Error::failed("機器との接続が切れました。")),
            Ok(size) => size,
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
                ) =>
            {
                0
            }
            Err(error) => return Err(disconnected(error)),
        };
        let mut responses = Vec::new();
        for &byte in &buffer[..size] {
            let Some(payload) = self.deframer.push(byte) else {
                continue;
            };
            // A frame cut off by an earlier session may not decode. Skip it.
            let Ok(response) = studio::Response::decode(payload.as_slice()) else {
                continue;
            };
            match response.r#type {
                Some(studio::response::Type::RequestResponse(response)) => responses.push(response),
                Some(studio::response::Type::Notification(notification)) => {
                    if let Some(studio::notification::Subsystem::Custom(notification)) =
                        notification.subsystem
                        && let Some(custom::notification::NotificationType::CustomNotification(
                            notification,
                        )) = notification.notification_type
                    {
                        self.notifications.push_back(notification);
                    }
                }
                None => {}
            }
        }
        Ok(responses)
    }
}

fn simple_error(response: meta::Response) -> Error {
    use meta::{ErrorConditions as Condition, response::ResponseType};
    let Some(ResponseType::SimpleError(condition)) = response.response_type else {
        return unexpected();
    };
    match Condition::try_from(condition) {
        Ok(Condition::UnlockRequired) => Error::locked(),
        Ok(Condition::RpcNotFound) => Error::failed("このファームウェアは操作に対応していません。"),
        Ok(Condition::MsgDecodeFailed) => Error::failed("機器が要求を読み取れませんでした。"),
        Ok(Condition::MsgEncodeFailed) => Error::failed("機器が応答を生成できませんでした。"),
        _ => Error::new(Kind::Refused, "機器が操作を拒否しました。"),
    }
}

pub fn unexpected() -> Error {
    Error::failed("機器から予期しない応答がありました。")
}

fn malformed() -> Error {
    Error::failed("機器からの応答を読み取れませんでした。")
}

fn disconnected(error: std::io::Error) -> Error {
    Error::failed(format!("機器と通信できませんでした: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_framing_bytes() {
        let payload = [1, START, 2, ESCAPE, END];
        let framed = frame(&payload);
        assert_eq!(framed.len(), payload.len() + 3 + 2);
        let mut deframer = Deframer::default();
        let frames: Vec<_> = [&[7, 8][..], &framed, &framed]
            .concat()
            .into_iter()
            .filter_map(|byte| deframer.push(byte))
            .collect();
        assert_eq!(frames, [payload, payload]);
    }

    #[test]
    fn restarts_at_a_new_frame_after_a_truncated_one() {
        let mut deframer = Deframer::default();
        let bytes = [&[START, 1, 2][..], &frame(&[3])].concat();
        let frames: Vec<_> = bytes.into_iter().filter_map(|b| deframer.push(b)).collect();
        assert_eq!(frames, [[3]]);
    }
}
