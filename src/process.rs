//! Running a helper program with a deadline. Every program tokeman waits on
//! (`security`, `launchctl`, `claude --version`) can stall under load, and a
//! wait without a bound can hold a lock for as long as it stalls.

use std::io::{Read, Write};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

/// Run `command` to completion with `input` on its stdin (or none), and kill
/// it if it is still running after `timeout`. Its stdout and stderr are read
/// as it writes them, so a child with much to say cannot stall on a full
/// pipe and be mistaken for a hung one.
pub fn output_bounded(
    command: &mut Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<Output> {
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("could not run {program}"))?;
    let writer = input.zip(child.stdin.take()).map(|(input, mut stdin)| {
        // Dropping stdin when done closes it, so the child sees the end.
        std::thread::spawn(move || stdin.write_all(&input))
    });
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{program} did not finish within {}s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    if let Some(writer) = writer {
        writer
            .join()
            .map_err(|_| anyhow::anyhow!("writing to {program} panicked"))?
            .with_context(|| format!("could not write to {program}"))?;
    }
    Ok(Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_child_past_its_deadline_is_killed_and_reported() {
        let started = Instant::now();
        let error = output_bounded(
            Command::new("/bin/sleep").arg("30"),
            None,
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "it did not wait out the child"
        );
        assert!(format!("{error:#}").contains("did not finish"), "{error:#}");
    }

    #[test]
    fn input_reaches_the_child_and_a_large_output_does_not_stall_it() {
        // 1 MiB through cat: far past a pipe buffer, which a poll that does
        // not read the pipe would mistake for a hang.
        let input = vec![b'x'; 1 << 20];
        let output = output_bounded(
            &mut Command::new("/bin/cat"),
            Some(input.clone()),
            Duration::from_secs(10),
        )
        .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, input);
    }
}
