//! Stop the coordinator only after the serving generation has allowed it.
//! Neither a manager error nor a lost acknowledgement permits a second start.
use super::*;
use agentdocker_core::protocol::FEATURE_PRESERVE_SESSIONS;
use agentdocker_host::presence::{self, Reading};
use anyhow::ensure;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Operation {
    Install,
    Remove,
    Restart,
    Stop { stop_agents: bool },
}

pub(super) fn kill_mode() -> Result<String> {
    let (status, out) = bounded(
        "systemctl",
        &["--user", "show", UNIT, "-p", "KillMode", "--value"],
    )
    .map_err(anyhow::Error::msg)?;
    ensure!(
        status.success() && !out.trim().is_empty(),
        "cannot read the live KillMode for {UNIT}"
    );
    Ok(out.trim().to_owned())
}

struct Prepared {
    ticket: Option<String>,
    pid: u32,
    running: usize,
    managed: usize,
}

impl Prepared {
    async fn cancel(&self, client: &Client) {
        if let Some(ticket) = &self.ticket {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                client.call(&Request::CancelDaemonStop {
                    ticket: ticket.clone(),
                }),
            )
            .await;
        }
    }
}

fn supervised(count: usize) -> String {
    match count {
        1 => "1 supervised session".into(),
        n => format!("{n} supervised sessions"),
    }
}

fn legacy_check(managed: usize, stop_agents: bool) -> Result<()> {
    ensure!(
        managed == 0 || stop_agents,
        "this older daemon would end {}. This upgrade cannot keep them running. Use agentdocker ps, then agentdocker stop <agent> for each one, or agentdocker daemon stop --stop-agents to end them all",
        supervised(managed)
    );
    Ok(())
}

async fn prepare(client: &Client, stop_agents: bool, manager_pid: Option<u32>) -> Result<Prepared> {
    let Response::Pong {
        features,
        pid: Some(pid),
        ..
    } = client.call(&Request::Ping).await?
    else {
        bail!("cannot identify the running daemon");
    };
    ensure!(
        manager_pid.is_none_or(|expected| expected == pid),
        "the service and socket refer to different daemons. Check agentdocker daemon status"
    );
    if features.iter().any(|s| s == FEATURE_PRESERVE_SESSIONS) {
        let Response::DaemonStopPrepared {
            ticket,
            running,
            managed,
        } = client
            .call(&Request::PrepareDaemonStop { stop_agents })
            .await?
        else {
            bail!("the daemon did not confirm it was ready to stop");
        };
        return Ok(Prepared {
            ticket: Some(ticket),
            pid,
            running,
            managed,
        });
    }
    legacy_sessions(client, stop_agents, pid).await
}

async fn legacy_sessions(client: &Client, stop_agents: bool, pid: u32) -> Result<Prepared> {
    let Response::Agents { agents, .. } = client
        .call(&Request::List {
            all: false,
            project: None,
            labels: Default::default(),
        })
        .await?
    else {
        bail!("cannot check the older daemon's supervised sessions")
    };
    let managed = agents.iter().filter(|a| a.managed).count();
    legacy_check(managed, stop_agents)?;
    Ok(Prepared {
        ticket: None,
        pid,
        running: agents.len() - managed,
        managed: 0,
    })
}

/// An older service that cannot hand over must keep its current install
/// while a destructive shutdown would still be necessary.
pub(crate) async fn check_activation(client: &Client) -> Result<()> {
    let lock = paths::daemon_lock(&agentdocker_host::dirs::home(), client.socket_path());
    match presence::observe(
        client.socket_path(),
        &lock,
        Instant::now() + Duration::from_secs(3),
    )
    .await
    .reading()
    {
        Reading::Vacant => return Ok(()),
        Reading::Ready => {}
        _ => bail!(
            "cannot confirm whether a daemon is running. Check agentdocker daemon status and try again"
        ),
    }
    let Response::Pong {
        features,
        experimental,
        pid: Some(pid),
        ..
    } = client.call(&Request::Ping).await?
    else {
        bail!("cannot identify the daemon before upgrading");
    };
    if !features.iter().any(|s| s == FEATURE_PRESERVE_SESSIONS)
        && !experimental.is_some_and(|e| e.reload)
    {
        legacy_sessions(client, false, pid).await?;
    }
    Ok(())
}

fn remaining(running: usize, managed: usize) -> String {
    let mut line = match running {
        0 => return "No sessions were running.".into(),
        1 => "Left 1 session running.".into(),
        n => format!("Left {n} sessions running."),
    };
    line.push_str(
        "\nTo end one session, use its name in place of <agent>.\nagentdocker stop <agent>",
    );
    if managed != 0 {
        line.push_str("\nTo end all supervised sessions and stop the daemon, run\nagentdocker daemon stop --stop-agents");
    }
    line
}

fn check_mode(mode: &str, managed: usize, operation: Operation) -> Result<()> {
    ensure!(
        managed == 0 || mode == "process",
        "KillMode={mode} could end {}. {}",
        supervised(managed),
        if operation == Operation::Install {
            "The updated unit still has an unsafe setting. Run systemctl --user cat agentd to check for an override."
        } else {
            "Run agentdocker daemon install to update the unit first."
        }
    );
    Ok(())
}

pub(super) async fn change(layout: &Layout, macos: bool, operation: Operation) -> Result<()> {
    let stop_agents = operation == Operation::Stop { stop_agents: true };
    if stop_agents {
        crate::sender::ensure_person_stop_agents()?;
    }
    let client = layout.client().with_start_timeout(None);
    let hold = client.hold_restart(&layout.home)?;
    let socket = client.socket_path();
    let lock = paths::daemon_lock(&layout.home, socket);
    let observed = presence::observe(socket, &lock, Instant::now() + Duration::from_secs(3)).await;
    let defined = installed(layout, macos);
    if operation == Operation::Remove && !defined {
        println!("No daemon service is installed. Sessions keep running.");
        return Ok(());
    }
    let (active, manager_pid) = if defined {
        match manager(layout, macos) {
            Manager::Running { pid: Some(pid) } => (true, Some(pid)),
            Manager::Running { pid: None } => {
                bail!("cannot verify the daemon service's process. Check agentdocker daemon status")
            }
            Manager::LoadedNotRunning => (macos, None),
            Manager::NotLoaded => (false, None),
            Manager::Unknown { reason } => bail!("cannot check the daemon service: {reason}"),
        }
    } else {
        (false, None)
    };
    let serving = match observed.reading() {
        Reading::Ready => true,
        Reading::Vacant if manager_pid.is_none() && stop_agents => {
            // A previous plain stop may have left owners to take back.
            client
                .start_held(&layout.home, &hold, SERVICE_READY_WAIT)
                .await?;
            true
        }
        Reading::Vacant if manager_pid.is_none() => false,
        _ => bail!(
            "cannot verify session ownership. Check agentdocker daemon status before stopping the daemon"
        ),
    };
    let mut install = install_plan(layout, macos);
    let prepared = if serving {
        let preparation = prepare(&client, stop_agents, manager_pid);
        let response = tokio::time::timeout(Duration::from_secs(18), preparation).await;
        Some(response.context(
            "daemon stop preparation timed out. Check agentdocker daemon status before retrying",
        )??)
    } else {
        None
    };
    let result = async {
        if !macos && operation == Operation::Install && defined {
            // Upgrade a legacy unit in place. daemon-reload alone sends no
            // stop signal. Verify the effective policy, including drop-ins.
            execute(
                &Plan {
                    files: std::mem::take(&mut install.files),
                    commands: vec![install.commands.remove(0)],
                    ..Plan::default()
                },
                false,
            )?;
        }
        let policy = if !macos && defined && (active || operation == Operation::Remove) {
            Some(kill_mode()?)
        } else {
            None
        };
        if let (Some(policy), Some(prep)) = (&policy, &prepared) {
            check_mode(policy, prep.managed, operation)?;
        }
        if operation == Operation::Remove {
            execute(&uninstall_plan(layout, macos), false)?;
        } else {
            if active {
                execute(&stop_plan(layout, macos), false)?;
            }
            if let Some(prep) = &prepared {
                tokio::time::timeout(
                    Duration::from_secs(7),
                    retire_checked(&client, Some(prep.pid)),
                )
                .await
                .context(
                    "the daemon did not confirm its exit. Check agentdocker daemon status",
                )??;
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Some(prep) = &prepared
        && (result.is_err() || operation == Operation::Remove)
    {
        prep.cancel(&client).await;
    }
    result?;
    match operation {
        Operation::Stop { .. } | Operation::Remove => {
            if let Some(prep) = prepared {
                println!("{}", remaining(prep.running, prep.managed));
            } else {
                println!("The daemon is already stopped. Existing sessions keep running.");
            }
        }
        Operation::Restart | Operation::Install => {
            if operation == Operation::Install {
                execute(&install, false)?;
            } else if defined {
                execute(&start_plan(layout, macos), false)?;
            } else {
                client
                    .start_held(&layout.home, &hold, SERVICE_READY_WAIT)
                    .await?;
            }
            wait_for_daemon(&client).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_safe_unit_can_stop_with_live_owners() {
        for mode in ["control-group", "mixed", "", "unknown"] {
            assert!(check_mode(mode, 1, Operation::Restart).is_err());
            assert!(check_mode(mode, 0, Operation::Restart).is_ok());
        }
        assert!(check_mode("process", 2, Operation::Restart).is_ok());
    }

    #[test]
    fn an_override_after_install_needs_inspection_instead_of_another_install() {
        let error = check_mode("control-group", 1, Operation::Install)
            .unwrap_err()
            .to_string();
        assert!(error.contains("systemctl --user cat agentd"));
        assert!(!error.contains("daemon install"));
        assert!(
            check_mode("mixed", 2, Operation::Restart)
                .unwrap_err()
                .to_string()
                .contains("daemon install")
        );
    }

    #[test]
    fn stop_counts_describe_the_sessions_found() {
        assert_eq!(remaining(0, 0), "No sessions were running.");
        assert!(remaining(1, 0).starts_with("Left 1 session running."));
        assert!(remaining(2, 1).starts_with("Left 2 sessions running."));
        assert!(
            legacy_check(1, false)
                .unwrap_err()
                .to_string()
                .contains("would end 1 supervised session.")
        );
    }

    #[test]
    fn older_daemon_needs_explicit_consent_before_a_destructive_stop() {
        assert!(legacy_check(0, false).is_ok());
        assert!(legacy_check(2, true).is_ok());
        assert!(
            legacy_check(2, false)
                .unwrap_err()
                .to_string()
                .contains("2 supervised")
        );
    }
}
