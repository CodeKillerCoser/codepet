//! Low-volume lifecycle diagnostics, independent of the Provider event queues.
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc, OnceLock,
};
use std::time::Instant;

static SINK: OnceLock<mpsc::SyncSender<String>> = OnceLock::new();
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// Connect to the embedding application's persistent log. The bounded bridge
/// keeps disk I/O off lifecycle locks and the shared event router.
pub fn set_provider_diagnostic_sink(sink: fn(&str)) {
    let (sender, receiver) = mpsc::sync_channel::<String>(256);
    if SINK.set(sender).is_ok() {
        std::thread::spawn(move || {
            for line in receiver {
                sink(&line);
            }
        });
    }
}

#[track_caller]
pub(crate) fn emit(event: &str, mut fields: Value) {
    // Routing identifiers come from peers; keep malformed identifiers bounded.
    if let Some(object) = fields.as_object_mut() {
        let mut truncated = false;
        for value in object.values_mut() {
            if let Value::String(text) = value {
                if text.len() > 512 {
                    *text = text.chars().take(128).collect();
                    truncated = true;
                }
            }
        }
        if truncated {
            object.insert("fieldsTruncated".into(), json!(true));
        }
    }
    let origin = crate::LogOrigin::capture();
    let line = json!({"schema":"codepet.provider.lifecycle.v1",
        "timestampUnixMs":origin.timestamp_unix_ms,"origin":origin,
        "diagnosticDroppedTotal":DROPPED.load(Ordering::Relaxed),
        "event":event,"fields":fields})
    .to_string();
    if let Some(sink) = SINK.get() {
        if sink.try_send(line).is_err() {
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
    } else {
        eprintln!("{line}");
    }
}

/// Deliberately do not persist free-form error messages/details, which can
/// contain prompts or malformed wire payloads. Fixed causes plus error codes
/// distinguish Host termination from a spontaneous process exit.
pub(crate) fn termination_cause(reason: Option<&str>) -> &'static str {
    match reason.unwrap_or("") {
        s if s.starts_with("Provider event processing queue") => "event_queue_overflow",
        s if s.starts_with("invalid Provider event:") => "invalid_provider_event",
        s if s.starts_with("Provider startup failed:") => "startup_failure",
        "Provider event worker closed" => "event_worker_closed",
        "Provider graceful shutdown failed" => "graceful_shutdown_failed",
        "Provider did not exit before the configured shutdown timeout" => "shutdown_timeout",
        "Provider process control channel closed" => "control_channel_closed",
        "Provider process handle dropped" => "handle_dropped",
        s if s.starts_with("Provider process exited with status:") => "child_exit",
        "" => "child_exit",
        _ => "host_termination",
    }
}

/// Fixed cause taxonomy for transport errors so lifecycle logs distinguish
/// backpressure, timeouts, and framing faults without copying free-form text.
pub(crate) fn transport_cause(message: &str) -> &'static str {
    match message {
        s if s.contains("receive lane is full") => "receive_lane_full",
        s if s.contains("receive lane admission timed out") => "receive_lane_timeout",
        s if s.contains("receive budget admission timed out") => "receive_budget_timeout",
        s if s.contains("incoming stream capacity exceeded") => "incoming_capacity_exceeded",
        s if s.contains("event lifetime exceeded") || s.contains("event stream expired") => {
            "event_stream_timeout"
        }
        s if s.contains("stream lifetime exceeded") => "stream_timeout",
        s if s.contains("idle timeout") => "idle_timeout",
        s if s.contains("exceeds receive limits") => "message_limit_exceeded",
        s if s.contains("negotiated limit") => "frame_limit_exceeded",
        s if s.contains("invalid message envelope") || s.contains("invalid message class") => {
            "invalid_envelope"
        }
        s if s.contains("response-only stream") => "unexpected_message",
        s if s.contains("closed") || s.contains("eof") || s.contains("EOF") => "connection_closed",
        _ => "transport_error",
    }
}

/// Records cancellation without treating it as a native turn interrupt.
pub(crate) struct Operation {
    event: &'static str,
    fields: Value,
    started: Instant,
    finished: bool,
}
impl Operation {
    #[track_caller]
    pub(crate) fn start(event: &'static str, mut fields: Value) -> Self {
        fields["phase"] = json!("started");
        emit(event, fields.clone());
        Self {
            event,
            fields,
            started: Instant::now(),
            finished: false,
        }
    }
    pub(crate) fn context(&mut self, key: &str, value: Value) {
        self.fields[key] = value;
    }
    pub(crate) fn finish(&mut self, error_code: Option<&str>) {
        self.fields["phase"] = json!("completed");
        self.fields["elapsedMs"] = json!(self.started.elapsed().as_millis() as u64);
        self.fields["errorCode"] = json!(error_code);
        self.fields["status"] = json!(if error_code.is_some() { "error" } else { "ok" });
        emit(self.event, self.fields.clone());
        self.finished = true;
    }
}
impl Drop for Operation {
    fn drop(&mut self) {
        if !self.finished {
            self.fields["phase"] = json!("response_cancelled");
            self.fields["elapsedMs"] = json!(self.started.elapsed().as_millis() as u64);
            emit(self.event, self.fields.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn termination_diagnostics_never_copy_untrusted_failure_text() {
        for (reason, expected) in [
            (
                "invalid Provider event: SECRET_PROMPT",
                "invalid_provider_event",
            ),
            (
                "Provider event processing queue exceeded its bounded capacity",
                "event_queue_overflow",
            ),
            ("malformed packet SECRET_TOKEN", "host_termination"),
        ] {
            assert_eq!(termination_cause(Some(reason)), expected);
        }
    }
}
