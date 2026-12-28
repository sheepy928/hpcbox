use super::{ledger::Broker, Request, Slurm};
use crate::{
    config::View,
    sandbox::BROKER,
    state::{uid, State},
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixListener,
    runtime::Runtime,
    sync::Semaphore,
    time::timeout,
};

const REQUEST: usize = 256 * 1024;
const RESPONSE: usize = 1024 * 1024;
const TIME: Duration = Duration::from_secs(5);
type Reply = Result<Value, String>;

/// Only this session's private Unix socket is bound into the agent. The
/// handle is a capability. Requests never supply a user, run ID or path.
pub fn listen(
    rt: &Runtime,
    socket: &Path,
    state: &State,
    slurm: Slurm,
    view: View,
    env: BTreeMap<String, String>,
) -> Result<()> {
    let broker = Broker::open(&state.root, Some((slurm, view, env)))?;
    let broker = Arc::new(Mutex::new(broker));
    let _guard = rt.enter();
    let listener = UnixListener::bind(socket)?;
    let sem = Arc::new(Semaphore::new(16));
    rt.spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            if !stream.peer_cred().is_ok_and(|p| p.uid() == uid()) {
                continue;
            }
            let Ok(permit) = sem.clone().try_acquire_owned() else {
                continue;
            };
            let broker = broker.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let _ = serve(stream, broker).await;
            });
        }
    });
    Ok(())
}

async fn serve(mut stream: tokio::net::UnixStream, broker: Arc<Mutex<Broker>>) -> Result<()> {
    let size = timeout(TIME, stream.read_u32()).await?? as usize;
    ensure!(size <= REQUEST, "request too large");
    let mut data = vec![0; size];
    timeout(TIME, stream.read_exact(&mut data)).await??;
    let reply: Reply = match serde_json::from_slice::<Request>(&data) {
        Ok(req) => {
            tokio::task::spawn_blocking(move || {
                let mut guard = broker.lock().map_err(|_| "broker stopped".to_owned())?;
                guard.handle(req).map_err(|e| e.to_string())
            })
            .await?
        }
        Err(_) => Err("invalid request".into()),
    };
    let data = serde_json::to_vec(&reply)?;
    ensure!(data.len() <= RESPONSE, "response too large");
    timeout(TIME, stream.write_u32(data.len() as u32)).await??;
    timeout(TIME, stream.write_all(&data)).await??;
    Ok(())
}

pub fn client(state: Option<&Path>, req: Request) -> Result<Value> {
    if let Some(p) = state {
        ensure!(
            !matches!(req, Request::Submit { .. }),
            "submission is only available inside an agent sandbox"
        );
        let state = State::open(Some(p), false)?;
        return Broker::open(&state.root, None)?.handle(req);
    }
    let mut socket = UnixStream::connect(BROKER).context(
        "no Slurm broker in this sandbox; outside a session specify --state DIR for management",
    )?;
    socket.set_read_timeout(Some(Duration::from_secs(95)))?;
    socket.set_write_timeout(Some(TIME))?;
    let bytes = serde_json::to_vec(&req)?;
    ensure!(bytes.len() <= REQUEST, "request exceeds 256 KiB");
    socket.write_all(&(bytes.len() as u32).to_be_bytes())?;
    socket.write_all(&bytes)?;
    let mut len = [0; 4];
    socket
        .read_exact(&mut len)
        .context("lost broker response, check jobs before retrying")?;
    let size = u32::from_be_bytes(len) as usize;
    ensure!(size <= RESPONSE, "response too large");
    let mut data = vec![0; size];
    socket.read_exact(&mut data)?;
    match serde_json::from_slice::<Reply>(&data)? {
        Ok(v) => Ok(v),
        Err(s) => bail!("{s}"),
    }
}
