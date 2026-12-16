use crate::controller::desktop::{BasicDesktopState, BasicWorkspace, WorkspaceId};
use crate::controller::utils::ReloadRx;
use crate::utils::ResultExt;
use anyhow::Context;
use serde::Deserialize;
use std::collections::{HashMap, hash_map};
use std::path;
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::sync::watch;
use tokio_util::task::AbortOnDropHandle;

// TODO: Detailed state (on hover/right click), including windows/clients, maybe using icons?

struct Instance {
    command: Box<path::Path>,
    event: Box<path::Path>,
}

fn mk_default_instance() -> anyhow::Result<Instance> {
    let var = |name| std::env::var_os(name).ok_or_else(|| anyhow::anyhow!("Missing ${name}"));

    let runtime_dir = var("XDG_RUNTIME_DIR")?;
    let inst_sign = var("HYPRLAND_INSTANCE_SIGNATURE")?;

    let mut base_path = path::PathBuf::from(runtime_dir);
    base_path.push("hypr");
    base_path.push(inst_sign);

    Ok(Instance {
        event: base_path.join(".socket2.sock").into(),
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

struct Events {
    _events_bg: AbortOnDropHandle<()>,
    ws_rx: watch::Receiver<()>,
    mon_rx: watch::Receiver<()>,
}

fn listen_events(inst: Arc<Instance>) -> Events {
    let (ws_tx, ws_rx) = watch::channel(());
    let (mon_tx, mon_rx) = watch::channel(());

    let read_loop = async move || -> anyhow::Result<()> {
        let mut stream = UnixStream::connect(&inst.event).await?;
        stream.shutdown().await?;

        let mut stream = tokio::io::BufReader::new(stream);

        let mut line = String::new();
        loop {
            if stream.read_line(&mut line).await? == 0 || !line.ends_with('\n') {
                log::debug!("Reached EOF in hyprland event stream");
                return Ok(());
            }
            log::trace!("Hyprland event: {}", line.trim());

            for ev in &[
                "createworkspace",
                "destroyworkspace",
                "moveworkspace",
                "renameworkspace",
            ] {
                if line.starts_with(ev) {
                    ws_tx.send_modify(|_| {});
                }
            }

            for ev in &[
                "workspace", //
                "focusedmon",
                "monitoradded",
                "monitorremoved",
            ] {
                if line.starts_with(ev) {
                    mon_tx.send_modify(|_| {});
                }
            }

            line.clear();
        }
    };

    let handle = tokio::spawn(async move {
        loop {
            read_loop().await.ok_or_log();
            tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
        }
    });

    Events {
        _events_bg: AbortOnDropHandle::new(handle),
        ws_rx,
        mon_rx,
    }
}

async fn run_bg(basic_tx: watch::Sender<BasicDesktopState>, mut reload_rx: ReloadRx) {
    let inst = Arc::new(loop {
        if let Some(inst) = mk_default_instance().ok_or_log() {
            break inst;
        }
        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
    });

    let mut workspaces = Default::default();

    // monitor id -> (monitor name, active workspace name)
    let mut monitors = HashMap::new();

    let Events {
        _events_bg,
        mut ws_rx,
        mut mon_rx,
    } = listen_events(inst.clone());

    ws_rx.mark_changed();
    mon_rx.mark_changed();

    loop {
        let (ws_upd, mon_upd) = tokio::select! {
            Some(()) = reload_rx.wait() => (true, true),
            Ok(()) = ws_rx.changed() => (true, false),
            Ok(()) = mon_rx.changed() => (false, true),
            else => break,
        };

        futures::future::join(
            async {
                if !ws_rx.borrow_and_update().has_changed() && !ws_upd {
                    return;
                }
                let Some(wss) = with_default_instance(async |inst| {
                    inst.hyprctl_json::<Vec<Workspace>>("j/workspaces").await
                })
                .await
                .context("Failed to fetch workspaces")
                .ok_or_log() else {
                    return;
                };
                workspaces = wss;
            },
            async {
                if !mon_rx.borrow_and_update().has_changed() && !mon_upd {
                    return;
                }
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
