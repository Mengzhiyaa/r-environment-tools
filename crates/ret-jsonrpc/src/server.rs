// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::{framing::read_frame, send_error, RequestId};
use serde_json::{self, Value};
use std::{
    collections::HashMap,
    io::{self, BufRead, BufReader},
    sync::{mpsc, Arc},
    thread,
    time::Duration,
};

type RequestHandler<C> = Arc<dyn Fn(Arc<C>, RequestId, Value)>;
type NotificationHandler<C> = Arc<dyn Fn(Arc<C>, Value)>;

pub struct HandlersKeyedByMethodName<C> {
    context: Arc<C>,
    requests: HashMap<&'static str, RequestHandler<C>>,
    notifications: HashMap<&'static str, NotificationHandler<C>>,
}

#[derive(Debug)]
struct RequestError {
    id: Option<RequestId>,
    code: i32,
    message: String,
}

impl<C> HandlersKeyedByMethodName<C> {
    pub fn new(context: Arc<C>) -> Self {
        Self {
            context,
            requests: HashMap::new(),
            notifications: HashMap::new(),
        }
    }

    pub fn add_request_handler<F>(&mut self, method: &'static str, handler: F)
    where
        F: Fn(Arc<C>, RequestId, Value) + Send + Sync + 'static,
    {
        self.requests.insert(method, Arc::new(handler));
    }

    pub fn add_notification_handler<F>(&mut self, method: &'static str, handler: F)
    where
        F: Fn(Arc<C>, Value) + Send + Sync + 'static,
    {
        self.notifications.insert(method, Arc::new(handler));
    }

    fn handle_request(&self, message: Value) -> Option<RequestError> {
        let id = message.get("id").cloned();
        let valid_id = id
            .as_ref()
            .is_none_or(|id| id.is_null() || id.is_string() || id.is_number());
        let method = message.get("method").and_then(Value::as_str);
        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || method.is_none()
            || !valid_id
        {
            return Some(RequestError {
                id: None,
                code: -32600,
                message: "Invalid JSON-RPC request".to_string(),
            });
        }
        let method = method.expect("method validated above");
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        if !params.is_null() && !params.is_object() && !params.is_array() {
            // Notifications never receive responses, including invalid params.
            return id.map(|id| RequestError {
                id: Some(id),
                code: -32602,
                message: "Invalid params".to_string(),
            });
        }
        if let Some(id) = id {
            if let Some(handler) = self.requests.get(method) {
                handler(self.context.clone(), id, params);
                None
            } else {
                Some(RequestError {
                    id: Some(id),
                    code: -32601,
                    message: format!("Method not found: {method}"),
                })
            }
        } else {
            if let Some(handler) = self.notifications.get(method) {
                handler(self.context.clone(), params);
            }
            None
        }
    }
}

const INPUT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Runs the standalone process transport until EOF or a fatal I/O error.
/// Pending output is discarded at shutdown; callers must finish subprocess cleanup
/// and exit the process rather than join workers blocked in external I/O.
pub fn start_server<C>(handlers: &HandlersKeyedByMethodName<C>) -> io::Result<()> {
    crate::initialize_output()?;
    let result = (|| {
        let (sender, receiver) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("ret-jsonrpc-input".to_string())
            .spawn(move || read_input(BufReader::new(io::stdin()), sender))?;
        dispatch_input(handlers, &receiver, crate::output_error)
    })();
    close_transport(result, crate::shutdown_output, crate::output_error)
}

fn close_transport(
    result: io::Result<()>,
    shutdown_output: impl FnOnce(),
    output_error: impl FnOnce() -> Option<io::Error>,
) -> io::Result<()> {
    shutdown_output();
    result.and(output_error().map_or(Ok(()), Err))
}

fn read_input(mut reader: impl BufRead, sender: mpsc::SyncSender<io::Result<Option<Vec<u8>>>>) {
    loop {
        let frame = read_frame(&mut reader);
        let terminal = !matches!(&frame, Ok(Some(_)));
        if sender.send(frame).is_err() || terminal {
            return;
        }
    }
}

fn dispatch_input<C>(
    handlers: &HandlersKeyedByMethodName<C>,
    receiver: &mpsc::Receiver<io::Result<Option<Vec<u8>>>>,
    output_error: impl Fn() -> Option<io::Error>,
) -> io::Result<()> {
    loop {
        if let Some(error) = output_error() {
            return Err(error);
        }
        match receiver.recv_timeout(INPUT_POLL_INTERVAL) {
            Ok(Ok(Some(payload))) => {
                if handle_payload(handlers, &payload).is_err() {
                    send_error(None, -32700, "Invalid JSONRPC JSON payload".to_string());
                }
            }
            Ok(Ok(None)) => return Ok(()),
            Ok(Err(error)) => return Err(error),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "JSONRPC input reader stopped without a terminal result",
                ));
            }
        }
    }
}

fn handle_payload<C>(
    handlers: &HandlersKeyedByMethodName<C>,
    payload: impl AsRef<[u8]>,
) -> Result<(), serde_json::Error> {
    let request = serde_json::from_slice(payload.as_ref())?;
    if let Some(error) = handlers.handle_request(request) {
        send_error(error.id, error.code, error.message);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framing::{MAX_HEADER_BYTES, MAX_PAYLOAD_BYTES};
    use serde_json::json;
    use std::io::Cursor;
    use std::sync::Mutex;

    #[test]
    fn output_failure_between_eof_and_close_is_not_reported_as_success() {
        let closed = std::cell::Cell::new(false);
        let result = close_transport(
            Ok(()),
            || closed.set(true),
            || {
                assert!(
                    closed.get(),
                    "output must be closed before its final error is read"
                );
                Some(io::Error::from(io::ErrorKind::BrokenPipe))
            },
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn transport_error_remains_primary_and_still_closes_output() {
        let closed = std::cell::Cell::new(false);
        let result = close_transport(
            Err(io::Error::from(io::ErrorKind::InvalidData)),
            || closed.set(true),
            || Some(io::Error::from(io::ErrorKind::BrokenPipe)),
        );
        assert!(closed.get());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(close_transport(Ok(()), || {}, || None).is_ok());
    }

    #[test]
    fn eof_finishes_without_dispatching() {
        let handlers = HandlersKeyedByMethodName::new(Arc::new(()));
        let (tx, rx) = mpsc::sync_channel(1);
        read_input(Cursor::new(Vec::<u8>::new()), tx);
        dispatch_input(&handlers, &rx, || None).unwrap();
    }

    #[test]
    fn reads_additional_headers_and_consecutive_frames() {
        let first = br#"{"jsonrpc":"2.0","id":1,"method":"configure"}"#;
        let second = br#"{"jsonrpc":"2.0","id":"two","method":"configure"}"#;
        let mut wire = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\ncontent-length:{}\r\n\r\n",
            first.len()
        )
        .into_bytes();
        wire.extend_from_slice(first);
        wire.extend_from_slice(format!("Content-Length: {}\r\n\r\n", second.len()).as_bytes());
        wire.extend_from_slice(second);
        let mut reader = Cursor::new(wire);
        assert_eq!(read_frame(&mut reader).unwrap(), Some(first.to_vec()));
        assert_eq!(read_frame(&mut reader).unwrap(), Some(second.to_vec()));
        assert_eq!(read_frame(&mut reader).unwrap(), None);
    }

    #[test]
    fn rejects_incomplete_invalid_and_oversized_frames() {
        for wire in [
            "Content-Length: 2\r\n",
            "Content-Length: 2\r\n\r\n{",
            "Content-Length: 1\r\nContent-Length: 1\r\n\r\nx",
            "Content-Length: invalid\r\n\r\n",
            "Content-Type: application/json\r\n\r\n",
        ] {
            assert!(read_frame(&mut Cursor::new(wire)).is_err(), "{wire:?}");
        }
        let oversized = format!("Content-Length: {}\r\n\r\n", MAX_PAYLOAD_BYTES + 1);
        assert!(read_frame(&mut Cursor::new(oversized)).is_err());
        assert!(read_frame(&mut Cursor::new(vec![b'x'; MAX_HEADER_BYTES + 1])).is_err());
    }

    #[test]
    fn preserves_string_large_signed_and_null_request_ids() {
        let received = Arc::new(Mutex::new(Vec::new()));
        let mut handlers = HandlersKeyedByMethodName::new(received.clone());
        handlers.add_request_handler("configure", |received, id, _| {
            received.lock().unwrap().push(id);
        });
        let ids = vec![
            json!("request-a"),
            json!(4294967297u64),
            json!(-7),
            Value::Null,
        ];
        for id in &ids {
            assert!(handlers
                .handle_request(json!({
                    "jsonrpc": "2.0", "id": id, "method": "configure"
                }))
                .is_none());
        }
        assert_eq!(*received.lock().unwrap(), ids);
    }

    #[test]
    fn unknown_notifications_are_silent_and_unknown_requests_keep_their_id() {
        let handlers = HandlersKeyedByMethodName::new(Arc::new(()));
        assert!(handlers
            .handle_request(json!({"jsonrpc": "2.0", "method": "unknown"}))
            .is_none());
        let error = handlers
            .handle_request(json!({
                "jsonrpc": "2.0", "id": "missing", "method": "unknown"
            }))
            .unwrap();
        assert_eq!(error.code, -32601);
        assert_eq!(error.id, Some(json!("missing")));
    }

    #[test]
    fn rejects_invalid_envelopes_and_ids() {
        let handlers = HandlersKeyedByMethodName::new(Arc::new(()));
        for message in [
            json!({"jsonrpc": "1.0", "id": 1, "method": "configure"}),
            json!({"jsonrpc": "2.0", "id": {}, "method": "configure"}),
            json!({"jsonrpc": "2.0", "id": 1}),
        ] {
            assert_eq!(handlers.handle_request(message).unwrap().code, -32600);
        }
    }
}
