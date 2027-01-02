use std::{
    io::{self, BufRead, BufReader, Read, Write},
    os::fd::AsRawFd,
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::{Value, json};

use super::Fault;

pub(super) const POLL: Duration = Duration::from_millis(25);
// Pi includes the conversation in agent_end. Bound memory, but leave room
// for long runs and large tool results near the final settle.
const MAX_FRAME: usize = 32 * 1024 * 1024;

pub(super) struct Process {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Lines<ChildStdout>,
    stderr: Lines<ChildStderr>,
}

pub(super) enum Input {
    Frame(Value),
    Progress,
    Idle,
    Eof,
}

impl Process {
    pub(super) fn spawn(command: &mut Command, started: &mut bool) -> io::Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        *started = true;
        let stdin = child.stdin.take().expect("piped input");
        let stdout = child.stdout.take().expect("piped output");
        let stderr = child.stderr.take().expect("piped diagnostics");
        let mut process = Self {
            child,
            stdin: Some(stdin),
            stdout: Lines::new(stdout),
            stderr: Lines::new(stderr),
        };
        let result = (|| {
            nonblocking(process.stdin.as_ref().unwrap())?;
            nonblocking(process.stdout.reader.get_ref())?;
            nonblocking(process.stderr.reader.get_ref())
        })();
        if let Err(error) = result {
            process.cleanup();
            return Err(error);
        }
        Ok(process)
    }

    pub(super) fn send(
        &mut self,
        command: Value,
        check: impl Fn() -> Result<(), Fault>,
    ) -> Result<(), Fault> {
        let mut bytes = serde_json::to_vec(&command).map_err(|_| Fault::Protocol)?;
        bytes.push(b'\n');
        let mut pending = bytes.as_slice();
        let stdin = self.stdin.as_mut().ok_or(Fault::Transport)?;
        let until = Instant::now() + Duration::from_secs(2);
        while !pending.is_empty() {
            check()?;
            if Instant::now() >= until {
                return Err(Fault::Transport);
            }
            match stdin.write(pending) {
                Ok(0) => return Err(Fault::Transport),
                Ok(size) => pending = &pending[size..],
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                Err(_) => return Err(Fault::Transport),
            }
        }
        Ok(())
    }

    pub(super) fn next(&mut self) -> Result<Input, Fault> {
        self.stderr.read()?;
        // Startup prompts do not necessarily end in a newline.
        if let Some(fault) = diagnostic(&self.stderr.frame) {
            return Err(fault);
        }
        let previous = if self.stdout.complete {
            0
        } else {
            self.stdout.frame.len()
        };
        let complete = self.stdout.read()?.is_some();
        if let Some(fault) = diagnostic(&self.stdout.frame) {
            return Err(fault);
        }
        if complete {
            if !self.stdout.complete {
                return Err(Fault::Protocol);
            }
            return parse_frame(&self.stdout.frame).map(Input::Frame);
        }
        if self.stdout.eof && self.stderr.eof {
            Ok(Input::Eof)
        } else if self.stdout.frame.len() > previous {
            Ok(Input::Progress)
        } else {
            Ok(Input::Idle)
        }
    }

    pub(super) fn output_closed(&self) -> bool {
        self.stdout.eof
    }

    pub(super) fn status(&mut self) -> Result<Option<ExitStatus>, Fault> {
        self.child.try_wait().map_err(|_| Fault::Transport)
    }

    pub(super) fn close_input(&mut self) {
        self.stdin = None;
    }

    pub(super) fn cleanup(&mut self) {
        self.close_input();
        // Give RPC EOF a chance to shut Pi down before escalating locally.
        if self.wait_for_exit(Duration::from_millis(500)) {
            return;
        }
        // PiVM forwards TERM to its SSH child. Neither TERM nor waiting on the
        // host launcher is proof about the guest process.
        if matches!(self.status(), Ok(None)) {
            // SAFETY: this is our unreaped child; its PID cannot be reused.
            unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
            if !self.wait_for_exit(Duration::from_secs(2)) {
                let _ = self.child.kill();
                self.wait_for_exit(Duration::from_secs(1));
            }
        }
    }

    fn wait_for_exit(&mut self, timeout: Duration) -> bool {
        let until = Instant::now() + timeout;
        loop {
            match self.status() {
                Ok(Some(_)) => return true,
                Ok(None) if Instant::now() < until => thread::sleep(POLL),
                _ => return false,
            }
        }
    }
}

fn parse_frame(line: &[u8]) -> Result<Value, Fault> {
    #[derive(Deserialize)]
    struct Envelope<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
        #[serde(rename = "toolName")]
        tool_name: Option<String>,
    }
    let envelope: Envelope<'_> = serde_json::from_slice(line).map_err(|_| Fault::Protocol)?;
    let scoped_tool = envelope.kind == "tool_execution_end"
        && matches!(
            envelope.tool_name.as_deref(),
            Some("routine_result" | "move_to_worktree")
        );
    if scoped_tool
        || matches!(
            envelope.kind,
            "response" | "turn_end" | "agent_settled" | "extension_ui_request"
        )
    {
        serde_json::from_slice(line).map_err(|_| Fault::Protocol)
    } else {
        // Validate JSON framing without materializing unused transcripts or tool payloads.
        Ok(json!({"type": envelope.kind}))
    }
}

fn nonblocking(fd: &impl AsRawFd) -> io::Result<()> {
    // SAFETY: the live pipe owns this fd; fcntl does not retain it.
    let fd = fd.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

struct Lines<R> {
    reader: BufReader<R>,
    frame: Vec<u8>,
    complete: bool,
    eof: bool,
}

impl<R: Read> Lines<R> {
    fn new(pipe: R) -> Self {
        Self {
            reader: BufReader::new(pipe),
            frame: Vec::new(),
            complete: false,
            eof: false,
        }
    }

    fn read(&mut self) -> Result<Option<&[u8]>, Fault> {
        if self.complete {
            self.frame.clear();
            self.complete = false;
        }
        if self.eof {
            return Ok(None);
        }
        let bytes = match self.reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                return Ok(None);
            }
            Err(_) => return Err(Fault::Transport),
        };
        if bytes.is_empty() {
            self.eof = true;
            // Never ignore a final unterminated frame or a bare startup prompt.
            return Ok((!self.frame.is_empty()).then_some(self.frame.as_slice()));
        }
        let end = bytes.iter().position(|byte| *byte == b'\n');
        let length = end.map_or(bytes.len(), |index| index + 1);
        if self.frame.len() + length > MAX_FRAME {
            return Err(Fault::Protocol);
        }
        self.frame.extend_from_slice(&bytes[..length]);
        self.reader.consume(length);
        self.complete = end.is_some();
        Ok(self.complete.then_some(self.frame.as_slice()))
    }
}

fn diagnostic(line: &[u8]) -> Option<Fault> {
    let prefix = line[..line.len().min(128)].trim_ascii_start();
    // Never persist this text; only known attention/TTY markers cross into history.
    if prefix.starts_with(b"Trust project folder?") {
        Some(Fault::Trust)
    } else if prefix.starts_with(b"Pseudo-terminal will not be allocated")
        || prefix.starts_with(b"Error: a TTY is required")
        || prefix.starts_with(b"Error: This command requires a TTY")
    {
        Some(Fault::Tty)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_multiple_frames_and_does_not_discard_partial_eof() {
        let mut lines = Lines::new(&b"{}\n{}\npartial"[..]);
        assert_eq!(lines.read().unwrap(), Some(&b"{}\n"[..]));
        assert_eq!(lines.read().unwrap(), Some(&b"{}\n"[..]));
        assert_eq!(lines.read().unwrap(), None);
        assert_eq!(lines.read().unwrap(), Some(&b"partial"[..]));
        assert_eq!(lines.read().unwrap(), None);
    }

    #[test]
    fn classifies_only_sanitized_attention_markers() {
        assert_eq!(
            diagnostic(b"Trust project folder? secret"),
            Some(Fault::Trust)
        );
        assert_eq!(diagnostic(b"Error: a TTY is required"), Some(Fault::Tty));
        assert_eq!(diagnostic(b"startup warning mentioning TTY"), None);
    }
}
