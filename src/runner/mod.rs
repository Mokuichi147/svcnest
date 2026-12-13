pub mod policy;

use crate::{
    config::{self, ServiceConfig},
    ipc::{self, RuntimeStatus, ServiceState},
    logging::{self, RotatingLog},
    paths::{Lock, Paths, atomic_write},
    process::{self, ProcessTree},
};
use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{io::BufReader, sync::mpsc};

#[derive(Deserialize, Serialize)]
pub enum Control {
    Stop,
}

pub async fn serve(paths: &Paths, name: &str) -> Result<()> {
    config::validate_name(name)?;
    process::prepare_supervisor()?;
    let interrupt = process::interrupt();
    tokio::pin!(interrupt);
    let config = config::load_named(paths, name)?;
    let timeout = Duration::from_millis(config.stop_timeout_ms);
    let (stop_tx, mut stop_rx) = mpsc::channel(1);
    // EOF、壊れた制御フレーム、Stop はいずれも安全な停止として扱う。
    tokio::spawn(async move {
        let mut reader = BufReader::new(tokio::io::stdin());
        let cause = match ipc::read_frame::<Control>(&mut reader).await {
            Ok(Some(Control::Stop)) => "stop-requested",
            Ok(None) => "control-input-closed",
            Err(_) => "control-input-error",
        };
        let _ = stop_tx.send(cause).await;
    });
    let mut output = tokio::io::stdout();
    let mut status = RuntimeStatus {
        state: ServiceState::Starting,
        ..Default::default()
    };
    emit(paths, name, &status, &mut output).await?;
    // daemon が落ちた直後は、旧 runner がツリーを回収してロックを手放すまで待つ。
    let deadline = Instant::now() + timeout + Duration::from_secs(8);
    let _lock = loop {
        if let Some(lock) = Lock::try_acquire(&paths.service_lock(name))? {
            break lock;
        }
        if Instant::now() >= deadline {
            status.state = ServiceState::Failed;
            status.reason = Some("service-in-use".to_owned());
            emit(paths, name, &status, &mut output).await?;
            return Ok(());
        }
        tokio::select! {
            _ = stop_rx.recv() => return Ok(()),
            _ = &mut interrupt => return Ok(()),
            _ = tokio::time::sleep(Duration::from_millis(50)) => (),
        }
    };
    if stop_rx.try_recv().is_ok() {
        return Ok(());
    }
    // daemon が先に終了しても、自分のロックと状態ファイルが /tmp の定期掃除で消されないようにする。
    #[cfg(unix)]
    let _keep_fresh = KeepFresh(crate::paths::spawn_keep_fresh({
        let files = vec![paths.service_lock(name), paths.status(name)];
        move || files.clone()
    }));
    let log = Arc::new(Mutex::new(RotatingLog::new(&paths.log(name))?));
    let mut backoff = policy::Backoff::default();
    loop {
        // 再起動のたびに取得し、rc や秘密情報の更新を反映する。
        let base = tokio::select! {
            cause = stop_rx.recv() => Err(cause.unwrap_or("control-input-closed")),
            _ = &mut interrupt => Err("interrupted"),
            base = process::base_environment(&config) => Ok(base),
        };
        let base = match base {
            Ok(base) => base,
            Err(cause) => {
                status.state = ServiceState::Stopped;
                status.reason = None;
                record_status_event(&log, &mut status, format!("stopped: cause={cause}"));
                let _ = emit(paths, name, &status, &mut output).await;
                return Ok(());
            }
        };
        let mut tree = match base.and_then(|base| ProcessTree::spawn(&config, false, &base)) {
            Ok(tree) => tree,
            Err(error) => {
                status.state = ServiceState::Failed;
                status.reason = Some("spawn-error".to_owned());
                record_status_event(&log, &mut status, format!("Spawn failed: {error:#}"));
                emit(paths, name, &status, &mut output).await?;
                return Ok(());
            }
        };
        // ログインシェルや env-file の読み取りなど、spawn 前の時間を安定稼働に含めない。
        let started = Instant::now();
        let stdout = tree
            .child
            .stdout
            .take()
            .context("Target stdout pipe missing")?;
        let stderr = tree
            .child
            .stderr
            .take()
            .context("Target stderr pipe missing")?;
        let mut stdout_task = tokio::spawn(logging::capture(stdout, "stdout", log.clone()));
        let mut stderr_task = tokio::spawn(logging::capture(stderr, "stderr", log.clone()));
        let mut stdout_done = None;
        let mut stderr_done = None;
        status.state = ServiceState::Running;
        status.pid = tree.child.id();
        status.started_at = Some(Utc::now());
        status.reason = None;
        let mut log_failed = record_event(
            &log,
            format!(
                "Started: pid={} restart={}",
                status.pid.context("Running target has no PID")?,
                config.restart
            ),
        )
        .is_err();
        // 出力先が切れた場合も target を停止してから runner を終了する。
        let mut manual = emit(paths, name, &status, &mut output).await.is_err();
        let mut stop_cause = "control-output-closed";
        let mut scan = tokio::time::interval(Duration::from_millis(150));
        let exit = if manual || log_failed {
            None
        } else {
            loop {
                tokio::select! {
                    cause = stop_rx.recv() => {
                        manual = true;
                        stop_cause = cause.unwrap_or("control-input-closed");
                        break None;
                    }
                    _ = &mut interrupt => {
                        manual = true;
                        stop_cause = "interrupted";
                        break None;
                    }
                    result = tree.child.wait() => break Some(result?),
                    result = &mut stdout_task, if stdout_done.is_none() => {
                        let result = result.map_err(anyhow::Error::from).and_then(|result| result);
                        log_failed |= result.is_err(); stdout_done = Some(result);
                        if log_failed { break None; }
                    }
                    result = &mut stderr_task, if stderr_done.is_none() => {
                        let result = result.map_err(anyhow::Error::from).and_then(|result| result);
                        log_failed |= result.is_err(); stderr_done = Some(result);
                        if log_failed { break None; }
                    }
                    _ = scan.tick() => { tree.refresh()?; }
                }
            }
        };
        if manual || log_failed {
            status.state = ServiceState::Stopping;
            let _ = emit(paths, name, &status, &mut output).await;
        }
        // 親が自然終了したときも子孫を完全に回収してから policy を判断する。
        let uptime = started.elapsed();
        let stopped = tree.stop(timeout, false).await?;
        let exit = exit.unwrap_or(stopped);
        if stdout_done.is_none() {
            stdout_done = Some(
                stdout_task
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result),
            );
        }
        if stderr_done.is_none() {
            stderr_done = Some(
                stderr_task
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result),
            );
        }
        log_failed |= stdout_done.is_some_and(|result| result.is_err())
            || stderr_done.is_some_and(|result| result.is_err());
        let (code, signal) = process::exit_details(exit);
        status.last_exit_code = code;
        status.last_exit_signal = signal;
        status.pid = None;
        status.started_at = None;
        if !log_failed {
            log_failed = record_event(
                &log,
                format!(
                    "Exited: code={} signal={} uptime={:.3}s",
                    code.map_or_else(|| "-".to_owned(), |code| code.to_string()),
                    signal.map_or_else(|| "-".to_owned(), |signal| signal.to_string()),
                    uptime.as_secs_f64()
                ),
            )
            .is_err();
        }
        if log_failed {
            status.state = ServiceState::Failed;
            status.reason = Some("log-error".to_owned());
            let _ = emit(paths, name, &status, &mut output).await;
            return Ok(());
        }
        if manual || !policy::should_restart(config.restart, exit.success(), false) {
            status.state = if !manual && !exit.success() {
                ServiceState::Failed
            } else {
                ServiceState::Stopped
            };
            status.reason = if manual {
                None
            } else if !exit.success() {
                Some("exit-failure".to_owned())
            } else {
                None
            };
            let message = format!(
                "{}: cause={} restart={}",
                status.state,
                if manual {
                    stop_cause
                } else if exit.success() {
                    "exit-success"
                } else {
                    "exit-failure"
                },
                config.restart
            );
            record_status_event(&log, &mut status, message);
            let _ = emit(paths, name, &status, &mut output).await;
            return Ok(());
        }
        let Some(delay) = backoff.next(Instant::now(), uptime) else {
            status.state = ServiceState::Failed;
            status.reason = Some("restart-limit".to_owned());
            record_status_event(&log, &mut status, "failed: cause=restart-limit".to_owned());
            let _ = emit(paths, name, &status, &mut output).await;
            return Ok(());
        };
        status.state = ServiceState::Backoff;
        status.reason = Some("restart-backoff".to_owned());
        record_status_event(
            &log,
            &mut status,
            format!(
                "Restart scheduled: delay={}s restart={}",
                delay.as_secs(),
                config.restart
            ),
        );
        if emit(paths, name, &status, &mut output).await.is_err()
            || status.state == ServiceState::Failed
        {
            return Ok(());
        }
        let cause = tokio::select! {
            cause = stop_rx.recv() => cause.unwrap_or("control-input-closed"),
            _ = &mut interrupt => "interrupted",
            _ = tokio::time::sleep(delay) => {
                status.restarts = status.restarts.saturating_add(1);
                continue;
            },
        };
        status.state = ServiceState::Stopped;
        status.reason = None;
        record_status_event(&log, &mut status, format!("stopped: cause={cause}"));
        let _ = emit(paths, name, &status, &mut output).await;
        return Ok(());
    }
}

fn record_event(log: &logging::SharedLog, message: String) -> Result<()> {
    log.lock()
        .map_err(|_| anyhow::anyhow!("Log writer lock poisoned"))?
        .record("svcnest", message.as_bytes())
}

fn record_status_event(log: &logging::SharedLog, status: &mut RuntimeStatus, message: String) {
    // 診断ログの失敗でも終了コードを保持し、呼び出し元で最終状態を保存・通知する。
    if record_event(log, message).is_err() {
        status.state = ServiceState::Failed;
        status.reason = Some("log-error".to_owned());
    }
}

async fn emit(
    paths: &Paths,
    name: &str,
    status: &RuntimeStatus,
    output: &mut (impl tokio::io::AsyncWrite + Unpin),
) -> Result<()> {
    atomic_write(&paths.status(name), &serde_json::to_vec(status)?)?;
    ipc::write_frame(output, status).await
}

pub fn stored_status(paths: &Paths, config: &ServiceConfig) -> RuntimeStatus {
    let status: Option<RuntimeStatus> = std::fs::read(paths.status(&config.name))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    match status {
        Some(status) if matches!(status.state, ServiceState::Stopped | ServiceState::Failed) => {
            status
        }
        _ => RuntimeStatus::default(),
    }
}

/// 破棄時に更新日時を進めるタスクを止める。
#[cfg(unix)]
pub(crate) struct KeepFresh(pub(crate) tokio::task::JoinHandle<()>);

#[cfg(unix)]
impl Drop for KeepFresh {
    fn drop(&mut self) {
        self.0.abort();
    }
}
