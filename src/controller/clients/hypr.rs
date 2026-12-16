use crate::controller::desktop::{BasicDesktopState, BasicWorkspace, WorkspaceId};
use crate::controller::utils::ReloadRx;
use crate::utils::ResultExt;
use anyhow::Context;
use futures::StreamExt;
use serde::Deserialize;
use std::collections::{HashMap, hash_map};
use std::path;
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::sync::watch;
use tokio_util::task::AbortOnDropHandle;

// TODO: Detailed state (on hover/right click), including windows/clients, maybe using icons?

struct Instance {
    command: Box<path::Path>,
}

fn mk_default_instance() -> anyhow::Result<Instance> {
    let var = |name| std::env::var_os(name).ok_or_else(|| anyhow::anyhow!("Missing ${name}"));

    let runtime_dir = var("XDG_RUNTIME_DIR")?;
    let inst_sign = var("HYPRLAND_INSTANCE_SIGNATURE")?;

    let mut base_path = path::PathBuf::from(runtime_dir);
    base_path.push("hypr");
    base_path.push(inst_sign);

    Ok(Instance {
        command: {
            base_path.push(".socket.sock");
            base_path.into()
        },
    })
}

fn default_instance() -> anyhow::Result<&'static Instance> {
    static INST: OnceLock<Instance> = OnceLock::new();
    if let Some(inst) = INST.get() {
        return Ok(inst);
    }

    let inst = mk_default_instance()?;
    Ok(INST.get_or_init(|| inst))
}
async fn with_default_instance<T>(
    f: impl AsyncFnOnce(&Instance) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    f(default_instance()?).await
}

impl Instance {
    async fn hyprctl_impl<T>(
        &self,
        cmd: impl AsRef<[u8]>,
        then: impl AsyncFnOnce(UnixStream) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let mut stream = UnixStream::connect(&self.command).await?;
        stream.write_all(cmd.as_ref()).await?;
        stream.shutdown().await?;
        then(stream).await
    }
    async fn hyprctl_okay(&self, cmd: impl AsRef<[u8]>) -> anyhow::Result<()> {
        self.hyprctl_impl(cmd, async |mut stream| {
            let mut resp = String::new();
            stream.read_to_string(&mut resp).await?;
            if resp == "ok" {
                Ok(())
            } else {
                Err(anyhow::Error::msg(resp))
            }
        })
        .await
    }
    async fn hyprctl_json<T: serde::de::DeserializeOwned>(
        &self,
        cmd: impl AsRef<[u8]>,
    ) -> anyhow::Result<T> {
        self.hyprctl_impl(cmd, async |mut stream| {
            let mut resp = String::new();
            stream.read_to_string(&mut resp).await?;
            serde_json::from_str(&resp).with_context(|| format!("Failed to parse json: {resp}"))
        })
        .await
    }
}

pub struct HyprClient {
    pub basic_rx: watch::Receiver<BasicDesktopState>,
    _background: AbortOnDropHandle<()>,
}
impl HyprClient {
    pub fn switch_workspace(&self, id: WorkspaceId) {
        tokio::spawn(async move {
            with_default_instance(async |inst| {
                inst.hyprctl_okay(format!(
                    "eval hl.dispatch(hl.dsp.focus({{workspace=\"{}\"}}))",
                    id.as_str()
                ))
                .await
            })
            .await
            .ok_or_log();
        });
    }
}

pub type RawMonitorId = i128;

#[derive(Deserialize)]
pub struct Monitor {
    pub id: RawMonitorId,
    pub name: String,
    #[serde(rename = "activeWorkspace")]
    pub active_workspace: WorkspaceBasic,
}
#[derive(Deserialize)]
pub struct Workspace {
    pub name: String,
    #[serde(rename = "monitorID")]
    pub monitor_id: Option<RawMonitorId>,
}
#[derive(Deserialize)]
pub struct WorkspaceBasic {
    pub name: String,
}

async fn run_bg(basic_tx: watch::Sender<BasicDesktopState>, mut reload_rx: ReloadRx) {
    let ev_rx = hyprland::event_listener::EventStream::new()
        .filter_map(async |res| res.context("Hyprland error").ok_or_log());
    tokio::pin!(ev_rx);

    let mut workspaces = Default::default();

    // monitor id -> (monitor name, active workspace name)
    let mut monitors = HashMap::new();

    loop {
        type HyprEvent = hyprland::event_listener::Event;
        let (upd_wss, upd_mons) = tokio::select! {
            Some(()) = reload_rx.wait() => (true, true),
            Some(ev) = ev_rx.next() => match ev {
                HyprEvent::MonitorAdded(_) => (false, true),
                HyprEvent::ActiveMonitorChanged(_) => (false, true),
                HyprEvent::MonitorRemoved(_) => (false, true),
                HyprEvent::WorkspaceChanged(_) => (false, true),

                HyprEvent::WorkspaceMoved(_) => (true, false),
                HyprEvent::WorkspaceAdded(_) => (true, false),
                HyprEvent::WorkspaceDeleted(_) => (true, false),
                HyprEvent::WorkspaceRenamed(_) => (true, false),

                _ => continue,
            },
        };

        futures::future::join(
            async {
                if upd_wss {
                    let Some(wss) = with_default_instance(async |inst| {
                        inst.hyprctl_json::<Vec<Workspace>>("j/workspaces").await
                    })
                    .await
                    .context("Failed to fetch workspaces")
                    .ok_or_log() else {
                        return;
                    };
                    workspaces = wss;
                }
            },
            async {
                if upd_mons {
                    let Some(mrs) = with_default_instance(async |inst| {
                        inst.hyprctl_json::<Vec<Monitor>>("j/monitors all").await
                    })
                    .await
                    .context("Failed to fetch monitors")
                    .ok_or_log() else {
                        return;
                    };
                    for Monitor {
                        id,
                        name,
                        active_workspace,
                        ..
                    } in mrs
                    {
                        match monitors.entry(id) {
                            hash_map::Entry::Occupied(mut e) => {
                                let (mname, mactive) = e.get_mut();
                                *mactive = active_workspace.name;
                                if mname as &str != name.as_str() {
                                    *mname = Arc::<str>::from(name.as_str());
                                }
                            }
                            hash_map::Entry::Vacant(e) => {
                                e.insert((name.into(), active_workspace.name));
                            }
                        }
                    }
                }
            },
        )
        .await;

        let mut workspaces: Vec<_> = workspaces
            .iter()
            .map(
                |Workspace {
                     name, monitor_id, ..
                 }| {
                    // TODO: String interning
                    let mon = monitor_id.and_then(|id| monitors.get(&id));
                    BasicWorkspace {
                        id: name.as_str().into(),
                        name: name.as_str().into(),
                        monitor: mon.as_ref().map(|(name, _)| name.clone()),
                        is_active: mon.is_some_and(|(_, active_id)| active_id == name),
                    }
                },
            )
            .collect();

        workspaces.sort_unstable_by(|w1, w2| w1.name.cmp(&w2.name));
        basic_tx.send_replace(BasicDesktopState { workspaces });
    }
}

pub fn connect(reload_rx: ReloadRx) -> HyprClient {
    let (basic_tx, basic_rx) = watch::channel(BasicDesktopState::default());
    HyprClient {
        _background: AbortOnDropHandle::new(tokio::spawn(run_bg(basic_tx, reload_rx))),
        basic_rx,
    }
}
