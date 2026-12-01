use std::{
    collections::BTreeMap,
    future::Future,
    io::{self, ErrorKind, Read as _},
    os::unix::process::ExitStatusExt,
    path::Path,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use rustix::{
    io::{Errno, ioctl_fionread, read},
    process::{Pid, Signal, WaitOptions, kill_process_group, waitpgid},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::unix::pipe::Receiver,
    process::{Child, Command},
};

use super::WorkExit;
use crate::config::Secret;

pub type Exports = BTreeMap<String, Secret>;

const TAIL_CHARS: usize = 2_000;
// A Unicode scalar uses at most four bytes. Keep enough bytes even if the entire tail does.
const TAIL_BYTES: usize = TAIL_CHARS * 4;

pub async fn run(
    script: &str,
    cwd: &Path,
    env: &[(&str, &str)],
    home: Option<&str>,
    stop: impl Future<Output = WorkExit>,
) -> Result<Exports, WorkExit> {
    let mut stop = std::pin::pin!(stop);
    tokio::select! {
        biased;
        reason = &mut stop => return Err(reason),
        () = std::future::ready(()) => {}
    }

    #[cfg(target_os = "linux")]
    let _subreaper = Subreaper::enable().map_err(|_| could_not_run())?;
    let mut exports = tempfile::Builder::new()
        .prefix("matarunner-env-")
        .tempfile()
        .map_err(|_| could_not_run())?;
    let (read_end, write_end) = io::pipe().map_err(|_| could_not_run())?;
    let mut output = Receiver::from_owned_fd(read_end.into()).map_err(|_| could_not_run())?;
    let stderr = write_end.try_clone().map_err(|_| could_not_run())?;
    let mut child = Command::new("/bin/sh")
        .arg("-s")
        .current_dir(cwd)
        .envs(env.iter().copied().chain(home.map(|home| ("HOME", home))))
        .env("MATARA_ENV_FILE", exports.path())
        .stdin(Stdio::piped())
        .stdout(write_end)
        .stderr(stderr)
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| could_not_run())?;
    let group = Pid::from_raw(child.id().expect("spawned setup has a PID").cast_signed())
        .expect("setup PID is positive");
    let mut stdin = child.stdin.take().expect("setup stdin is piped");
    let send = async move {
        match stdin.write_all(script.as_bytes()).await {
            // The script can exit early without reading all of stdin.
            Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(()),
            result => result,
        }
    };
    let outcome = tokio::select! {
        biased;
        reason = &mut stop => Err(reason),
        result = async { tokio::try_join!(collect(&mut child, &mut output), send) } => {
            result.map(|(finished, ())| finished).map_err(|_| could_not_run())
        }
    };
    let (status, tail) = match outcome {
        Ok(finished) => finished,
        Err(reason) => {
            // Kill the group before waiting so descendants can't outlive an interrupted setup.
            let _ = kill_process_group(group, Signal::KILL);
            let _ = child.wait().await;
            while reap_group(group) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            return Err(reason);
        }
    };
    reap_group(group);
    if status.success() {
        let mut input = String::new();
        exports
            .read_to_string(&mut input)
            .map_err(|_| invalid_exports())?;
        parse(&input).ok_or_else(invalid_exports)
    } else {
        let status = match (status.code(), status.signal()) {
            (Some(code), _) => format!("exit status {code}"),
            (_, Some(signal)) => format!("signal {signal}"),
            _ => return Err(could_not_run()),
        };
        let decoded = String::from_utf8_lossy(&tail);
        let first = decoded
            .char_indices()
            .rev()
            .nth(TAIL_CHARS - 1)
            .map_or(0, |(i, _)| i);
        Err(WorkExit::SetupFailed {
            reason: format!("Station setup failed ({status})."),
            output: decoded[first..].replace('\0', "�"),
        })
    }
}

fn parse(input: &str) -> Option<Exports> {
    let mut exports = Exports::new();
    for line in input.split_terminator('\n') {
        let (name, value) = line.split_once('=')?;
        let mut bytes = name.bytes();
        if name.starts_with("MATARA_")
            || !bytes
                .next()
                .is_some_and(|b| b == b'_' || b.is_ascii_alphabetic())
            || !bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric())
            || value.contains('\0')
        {
            return None;
        }
        exports.insert(name.to_owned(), Secret(value.to_owned()));
    }
    Some(exports)
}

fn invalid_exports() -> WorkExit {
    "Station setup wrote an invalid environment export file."
        .to_owned()
        .into()
}

async fn collect(child: &mut Child, pipe: &mut Receiver) -> io::Result<(ExitStatus, Vec<u8>)> {
    let mut tail = Vec::with_capacity(TAIL_BYTES);
    let mut buf = [0; 4096];
    let status = loop {
        tokio::select! {
            biased;
            status = child.wait() => break status?,
            n = pipe.read(&mut buf) => {
                let n = n?;
                if n == 0 {
                    return Ok((child.wait().await?, tail));
                }
                append(&mut tail, &buf[..n]);
            }
        }
    };
    // Drain what the shell left in the pipe. A background job may still hold a writer open.
    let mut remaining = ioctl_fionread(&*pipe)? as usize;
    while remaining > 0 {
        let take = remaining.min(buf.len());
        let n = read(&*pipe, &mut buf[..take])?;
        if n == 0 {
            break;
        }
        append(&mut tail, &buf[..n]);
        remaining -= n;
    }
    Ok((status, tail))
}

fn append(tail: &mut Vec<u8>, bytes: &[u8]) {
    let overflow = (tail.len() + bytes.len()).saturating_sub(TAIL_BYTES);
    tail.drain(..overflow);
    tail.extend_from_slice(bytes);
}

fn could_not_run() -> WorkExit {
    WorkExit::SetupFailed {
        reason: "Station setup could not run.".into(),
        output: String::new(),
    }
}

/// Whether this process still has running children in the setup group.
fn reap_group(group: Pid) -> bool {
    loop {
        match waitpgid(group, WaitOptions::NOHANG) {
            Ok(Some(_)) | Err(Errno::INTR) => continue,
            Ok(None) => return true,
            Err(_) => return false,
        }
    }
}

// Linux normally reparents orphans to init. Adopt setup's orphans long enough to reap
// them ourselves on interruption, even if the runner is launched outside its container.
#[cfg(target_os = "linux")]
struct Subreaper(Option<Pid>);

#[cfg(target_os = "linux")]
impl Subreaper {
    fn enable() -> rustix::io::Result<Self> {
        use rustix::process::{child_subreaper, getpid, set_child_subreaper};
        let previous = child_subreaper()?;
        set_child_subreaper(Some(getpid()))?;
        Ok(Self(previous))
    }
}

#[cfg(target_os = "linux")]
impl Drop for Subreaper {
    fn drop(&mut self) {
        let _ = rustix::process::set_child_subreaper(self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_values_are_literal_and_the_last_assignment_wins() {
        let exports =
            parse("FIRST=old\nEMPTY=\nFIRST=  'a=b' \\$x # literal  \n_UNDERSCORE9=ok").unwrap();
        assert_eq!(exports["FIRST"].expose(), "  'a=b' \\$x # literal  ");
        assert_eq!(exports["EMPTY"].expose(), "");
        assert_eq!(exports["_UNDERSCORE9"].expose(), "ok");
        assert!(parse("").unwrap().is_empty());
    }

    #[test]
    fn refuses_invalid_names_lines_nuls_and_the_reserved_namespace() {
        for input in [
            "MISSING",
            "\n",
            "GOOD=1\n\n",
            "=value",
            " HAS_SPACE=value",
            "9FIRST=value",
            "HAS-DASH=value",
            "é=value",
            "MATARA_=value",
            "MATARA_TOKEN=value",
            "GOOD=bad\0value",
        ] {
            assert!(parse(input).is_none());
        }
    }
}
