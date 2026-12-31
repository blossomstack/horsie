use chrono::{DateTime, Utc};
use horsie_core::{AgentError, Result, new_id};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;

/// Maximum buffered output bytes kept per background job (combined stdout/stderr stream).
const MAX_BUFFER_BYTES: usize = 256 * 1024;
/// Maximum characters returned in a single `bash_output` / `bash_stop` response.
pub const MAX_OUTPUT_CHARS: usize = 24_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Exited(i32),
    Stopped,
}

impl JobStatus {
    pub fn label(&self) -> String {
        match self {
            JobStatus::Running => "running".to_string(),
            JobStatus::Exited(code) => format!("exited (code {code})"),
            JobStatus::Stopped => "stopped".to_string(),
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, JobStatus::Running)
    }
}

struct JobBuffer {
    /// Rolling byte buffer capped at `MAX_BUFFER_BYTES`.
    bytes: VecDeque<u8>,
    /// Total bytes ever appended to this job's buffer.
    total_written: usize,
    /// Byte offset (in `total_written` coordinates) already read by incremental `bash_output`.
    read_cursor: usize,
    /// Whether older bytes were evicted due to buffer cap.
    evicted_any: bool,
}

impl JobBuffer {
    fn new() -> Self {
        Self {
            bytes: VecDeque::new(),
            total_written: 0,
            read_cursor: 0,
            evicted_any: false,
        }
    }

    fn append(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.total_written += data.len();
        if data.len() >= MAX_BUFFER_BYTES {
            self.bytes.clear();
            let tail = &data[data.len() - MAX_BUFFER_BYTES..];
            self.bytes.extend(tail);
            self.evicted_any = true;
            return;
        }
        let overflow = (self.bytes.len() + data.len()).saturating_sub(MAX_BUFFER_BYTES);
        if overflow > 0 {
            self.bytes.drain(..overflow);
            self.evicted_any = true;
        }
        self.bytes.extend(data);
    }

    /// Reads either all buffered bytes (`from_start == true`) or only unread bytes since the last
    /// incremental read (`from_start == false`). Advances `read_cursor` when `advance_cursor` is true.
    fn read(&mut self, from_start: bool, advance_cursor: bool) -> (String, bool) {
        let buffer_start = self.total_written.saturating_sub(self.bytes.len());
        let start_abs = if from_start {
            buffer_start
        } else {
            self.read_cursor.max(buffer_start)
        };
        let skipped_evicted = (!from_start && self.read_cursor < buffer_start)
            || (from_start && self.evicted_any);

        let local_start = start_abs.saturating_sub(buffer_start).min(self.bytes.len());
        let slice: Vec<u8> = self.bytes.iter().skip(local_start).copied().collect();
        if advance_cursor {
            self.read_cursor = self.total_written;
        }
        (String::from_utf8_lossy(&slice).into_owned(), skipped_evicted)
    }

    fn unread_bytes(&self) -> usize {
        self.total_written.saturating_sub(self.read_cursor)
    }
}

struct JobState {
    status: JobStatus,
    finished_at: Option<DateTime<Utc>>,
    buffer: JobBuffer,
    stop_tx: Option<oneshot::Sender<()>>,
}

struct BackgroundJob {
    id: String,
    session_id: String,
    command: String,
    pid: Option<u32>,
    started_at: DateTime<Utc>,
    state: Mutex<JobState>,
    notify: Notify,
}

#[derive(Debug, Clone)]
pub struct JobSnapshot {
    pub id: String,
    pub command: String,
    pub pid: Option<u32>,
    pub status: JobStatus,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub output: String,
    pub output_truncated_head: bool,
    pub total_bytes: usize,
}

#[derive(Debug, Clone)]
pub struct JobSummary {
    pub id: String,
    pub command: String,
    pub pid: Option<u32>,
    pub status: JobStatus,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub unread_bytes: usize,
}

/// Manages background shell commands spawned via `bash(background: true)`.
#[derive(Default)]
pub struct BackgroundJobManager {
    jobs: Mutex<HashMap<String, Arc<BackgroundJob>>>,
}

impl BackgroundJobManager {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Spawns a shell command in the background and returns its initial summary.
    pub fn spawn(
        &self,
        session_id: &str,
        working_dir: &Path,
        command: &str,
    ) -> std::io::Result<JobSummary> {
        // `/bin/sh -lc` on Unix, Git Bash on Windows (#HorsieDev/214).
        let mut cmd = Command::from(
            horsie_core::git_bash::shell_command(command, true).map_err(std::io::Error::other)?,
        );
        cmd.current_dir(working_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        #[cfg(unix)]
        {
            // Place the child in its own process group so stopping it terminates child processes too.
            cmd.process_group(0);
        }

        let mut child = cmd.spawn()?;
        let pid = child.id();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let id = format!("bg_{}", &new_id()[..8]);
        let started_at = Utc::now();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();

        let job = Arc::new(BackgroundJob {
            id: id.clone(),
            session_id: session_id.to_string(),
            command: command.to_string(),
            pid,
            started_at,
            state: Mutex::new(JobState {
                status: JobStatus::Running,
                finished_at: None,
                buffer: JobBuffer::new(),
                stop_tx: Some(stop_tx),
            }),
            notify: Notify::new(),
        });

        self.jobs
            .lock()
            .expect("background jobs lock poisoned")
            .insert(id.clone(), job.clone());

        let stdout_task = stdout.map(|mut reader| {
            let job = job.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = reader.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    {
                        let mut st = job.state.lock().expect("job state lock poisoned");
                        st.buffer.append(&buf[..n]);
                    }
                    job.notify.notify_waiters();
                }
            })
        });

        let stderr_task = stderr.map(|mut reader| {
            let job = job.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = reader.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    {
                        let mut st = job.state.lock().expect("job state lock poisoned");
                        st.buffer.append(&buf[..n]);
                    }
                    job.notify.notify_waiters();
                }
            })
        });

        let watcher_job = job.clone();
        tokio::spawn(async move {
            let mut stopped_by_request = false;
            let exit_status = tokio::select! {
                res = child.wait() => res.ok(),
                _ = stop_rx => {
                    stopped_by_request = true;
                    terminate_process_group(pid, &mut child).await;
                    child.wait().await.ok()
                }
            };

            // Give stdout/stderr readers a short moment to drain any buffered output.
            if let Some(t) = stdout_task {
                let _ = tokio::time::timeout(Duration::from_millis(250), t).await;
            }
            if let Some(t) = stderr_task {
                let _ = tokio::time::timeout(Duration::from_millis(250), t).await;
            }

            {
                let mut st = watcher_job.state.lock().expect("job state lock poisoned");
                st.stop_tx = None;
                st.finished_at = Some(Utc::now());
                st.status = if stopped_by_request {
                    JobStatus::Stopped
                } else {
                    let code = exit_status.and_then(|s| s.code()).unwrap_or(-1);
                    JobStatus::Exited(code)
                };
            }
            watcher_job.notify.notify_waiters();
        });

        Ok(JobSummary {
            id,
            command: command.to_string(),
            pid,
            status: JobStatus::Running,
            started_at,
            finished_at: None,
            unread_bytes: 0,
        })
    }

    fn get_job(&self, session_id: &str, job_id: &str) -> Option<Arc<BackgroundJob>> {
        let guard = self.jobs.lock().expect("background jobs lock poisoned");
        let job = guard.get(job_id)?;
        if job.session_id == session_id {
            Some(job.clone())
        } else {
            None
        }
    }

    /// Lists all background jobs belonging to `session_id`, newest first.
    pub fn list(&self, session_id: &str) -> Vec<JobSummary> {
        let jobs: Vec<Arc<BackgroundJob>> = {
            let guard = self.jobs.lock().expect("background jobs lock poisoned");
            guard
                .values()
                .filter(|j| j.session_id == session_id)
                .cloned()
                .collect()
        };

        let mut summaries: Vec<JobSummary> = jobs
            .into_iter()
            .map(|job| {
                let st = job.state.lock().expect("job state lock poisoned");
                JobSummary {
                    id: job.id.clone(),
                    command: job.command.clone(),
                    pid: job.pid,
                    status: st.status.clone(),
                    started_at: job.started_at,
                    finished_at: st.finished_at,
                    unread_bytes: st.buffer.unread_bytes(),
                }
            })
            .collect();

        summaries.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        summaries
    }

    /// Reads status and output for `job_id`. If `wait_secs > 0` and the job is running with no
    /// unread output yet (when `from_start` is false), waits up to `wait_secs` for output or exit.
    pub async fn read_output(
        &self,
        session_id: &str,
        job_id: &str,
        from_start: bool,
        wait_secs: u64,
        cancel: &CancellationToken,
    ) -> Result<Option<JobSnapshot>> {
        let Some(job) = self.get_job(session_id, job_id) else {
            return Ok(None);
        };

        if wait_secs > 0 {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_secs.min(60));
            loop {
                let notified = job.notify.notified();
                let should_return = {
                    let st = job.state.lock().expect("job state lock poisoned");
                    !st.status.is_running() || (!from_start && st.buffer.unread_bytes() > 0)
                };
                if should_return {
                    break;
                }
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    break;
                }
                let remaining = deadline - now;
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AgentError::Interrupted),
                    _ = notified => {},
                    _ = tokio::time::sleep(remaining) => break,
                }
            }
        }

        let snapshot = {
            let mut st = job.state.lock().expect("job state lock poisoned");
            let (output, output_truncated_head) = st.buffer.read(from_start, true);
            JobSnapshot {
                id: job.id.clone(),
                command: job.command.clone(),
                pid: job.pid,
                status: st.status.clone(),
                started_at: job.started_at,
                finished_at: st.finished_at,
                output,
                output_truncated_head,
                total_bytes: st.buffer.total_written,
            }
        };

        Ok(Some(snapshot))
    }

    /// Stops a running background job and returns its final snapshot (with any remaining unread output).
    pub async fn stop(
        &self,
        session_id: &str,
        job_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<JobSnapshot>> {
        let Some(job) = self.get_job(session_id, job_id) else {
            return Ok(None);
        };

        let stop_tx = {
            let mut st = job.state.lock().expect("job state lock poisoned");
            st.stop_tx.take()
        };

        if let Some(tx) = stop_tx {
            let _ = tx.send(());
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let notified = job.notify.notified();
                let running = {
                    let st = job.state.lock().expect("job state lock poisoned");
                    st.status.is_running()
                };
                if !running {
                    break;
                }
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AgentError::Interrupted),
                    _ = notified => {},
                    _ = tokio::time::sleep(deadline - now) => break,
                }
            }
        }

        let snapshot = {
            let mut st = job.state.lock().expect("job state lock poisoned");
            let (output, output_truncated_head) = st.buffer.read(false, true);
            JobSnapshot {
                id: job.id.clone(),
                command: job.command.clone(),
                pid: job.pid,
                status: st.status.clone(),
                started_at: job.started_at,
                finished_at: st.finished_at,
                output,
                output_truncated_head,
                total_bytes: st.buffer.total_written,
            }
        };

        Ok(Some(snapshot))
    }
}

impl Drop for BackgroundJobManager {
    fn drop(&mut self) {
        if let Ok(guard) = self.jobs.lock() {
            for job in guard.values() {
                if let Ok(mut st) = job.state.lock() {
                    if let Some(tx) = st.stop_tx.take() {
                        let _ = tx.send(());
                    }
                }
            }
        }
    }
}

async fn terminate_process_group(pid: Option<u32>, child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        let pgid_arg = format!("-{pid}");
        let _ = Command::new("/bin/kill")
            .args(["-TERM", "--", &pgid_arg])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;

        // Give the process group a brief grace period to exit cleanly.
        if tokio::time::timeout(Duration::from_millis(500), child.wait())
            .await
            .is_ok()
        {
            return;
        }

        let _ = Command::new("/bin/kill")
            .args(["-KILL", "--", &pgid_arg])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }

    let _ = child.kill().await;
}

pub fn truncate_output(text: String) -> String {
    if text.chars().count() > MAX_OUTPUT_CHARS {
        let truncated: String = text.chars().take(MAX_OUTPUT_CHARS).collect();
        format!("{truncated}\n... [truncated]")
    } else {
        text
    }
}

pub fn format_elapsed(started_at: DateTime<Utc>, finished_at: Option<DateTime<Utc>>) -> String {
    let end = finished_at.unwrap_or_else(Utc::now);
    let secs = (end - started_at).num_seconds().max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    #[cfg(unix)] // Unix-only: runs commands via /bin/sh and Unix process groups; Windows shell support is #HorsieDev/211 phase 2
    #[tokio::test]
    async fn background_job_lifecycle_and_incremental_output() {
        let mgr = BackgroundJobManager::new();
        let dir = std::env::temp_dir();
        let cancel = CancellationToken::new();

        let summary = mgr
            .spawn(
                "sess-1",
                &dir,
                "printf 'line1\\n'; sleep 0.2; printf 'line2\\n'",
            )
            .expect("spawn");
        assert_eq!(summary.status, JobStatus::Running);

        // Wait for first output
        let snap1 = mgr
            .read_output("sess-1", &summary.id, false, 5, &cancel)
            .await
            .unwrap()
            .expect("job exists");
        assert!(snap1.output.contains("line1"));

        // Wait until finished (second output + exit)
        let mut combined = snap1.output;
        let mut final_status = snap1.status;
        for _ in 0..10 {
            if !final_status.is_running() {
                break;
            }
            let snap = mgr
                .read_output("sess-1", &summary.id, false, 5, &cancel)
                .await
                .unwrap()
                .expect("job exists");
            combined.push_str(&snap.output);
            final_status = snap.status;
        }
        assert_eq!(final_status, JobStatus::Exited(0));
        assert!(combined.contains("line2"));

        // Incremental read after completion has no new output
        let empty = mgr
            .read_output("sess-1", &summary.id, false, 0, &cancel)
            .await
            .unwrap()
            .expect("job exists");
        assert!(empty.output.is_empty());

        // `from_start: true` replays full output
        let full = mgr
            .read_output("sess-1", &summary.id, true, 0, &cancel)
            .await
            .unwrap()
            .expect("job exists");
        assert!(full.output.contains("line1"));
        assert!(full.output.contains("line2"));
    }

    #[cfg(unix)] // Unix-only: runs commands via /bin/sh and Unix process groups; Windows shell support is #HorsieDev/211 phase 2
    #[tokio::test]
    async fn background_job_stop_and_session_isolation() {
        let mgr = BackgroundJobManager::new();
        let dir = std::env::temp_dir();
        let cancel = CancellationToken::new();

        let summary = mgr
            .spawn("sess-a", &dir, "echo started; sleep 60")
            .expect("spawn");

        // Another session cannot see or stop sess-a's job
        assert!(mgr.list("sess-b").is_empty());
        assert!(
            mgr.read_output("sess-b", &summary.id, false, 0, &cancel)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            mgr.stop("sess-b", &summary.id, &cancel)
                .await
                .unwrap()
                .is_none()
        );

        // Wait for initial output so process is definitely running
        let snap = mgr
            .read_output("sess-a", &summary.id, false, 5, &cancel)
            .await
            .unwrap()
            .expect("job exists");
        assert!(snap.output.contains("started"));
        assert!(snap.status.is_running());

        // Stop the job
        let stopped = mgr
            .stop("sess-a", &summary.id, &cancel)
            .await
            .unwrap()
            .expect("job exists");
        assert_eq!(stopped.status, JobStatus::Stopped);

        // Listing in sess-a reflects stopped status
        let list = mgr.list("sess-a");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, summary.id);
        assert_eq!(list[0].status, JobStatus::Stopped);
    }
}
