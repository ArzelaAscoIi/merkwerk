//! "merkwerk is transcribing" over your camera, through OBS: while a recording runs, merkwerk
//! shows a text source named `merkwerk` in OBS's current scene and hides it when the recording
//! ends, so people who see you through OBS Virtual Camera know the call is transcribed.
//! Talks obs-websocket v5 (built into OBS 28+, Tools → WebSocket Server Settings). Without OBS
//! nothing happens; the recording never waits for it.

use crate::state::Shared;
use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    net::{TcpStream, ToSocketAddrs},
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Sender},
    },
    time::Duration,
};
use tungstenite::{Message, WebSocket};

/// The OBS source merkwerk shows and hides; move or restyle it in OBS, merkwerk only toggles it.
const SOURCE: &str = "merkwerk";
#[cfg(windows)]
const TEXT_KIND: &str = "text_gdiplus_v3";
#[cfg(not(windows))]
const TEXT_KIND: &str = "text_ft2_source_v2";

#[derive(Clone)]
struct Obs {
    addr: String,
    password: String,
    text: String,
}

enum Job {
    Show(Obs),
    Hide(Obs),
    /// Dropped by the worker once everything queued before it is done.
    Done(#[allow(dead_code)] Sender<()>),
}

/// One worker runs all jobs in order, so a hide never overtakes its show and the recording waits
/// for neither.
static WORKER: LazyLock<Sender<Job>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for job in rx {
            let res = match job {
                Job::Show(obs) => show(&obs),
                Job::Hide(obs) => hide(&obs),
                Job::Done(_) => Ok(()),
            };
            if let Err(e) = res {
                eprintln!("obs watermark: {e:#}");
            }
        }
    });
    tx
});

/// Where the watermark was shown and still has to be hidden.
static SHOWN: LazyLock<Shared<Option<Obs>>> = LazyLock::new(Default::default);

/// Shows the watermark now and hides it when dropped, also when the recording fails.
pub struct Watermark;

impl Watermark {
    /// None when the watermark is off in the menu.
    pub fn on(cfg: &crate::config::Config) -> Option<Self> {
        cfg.watermark().then(|| {
            Self::show(Obs {
                addr: cfg.obs_addr(),
                password: cfg.obs_password(),
                text: cfg.watermark_text(),
            })
        })
    }

    fn show(obs: Obs) -> Self {
        SHOWN.set(Some(obs.clone()));
        let _ = WORKER.send(Job::Show(obs));
        Watermark
    }
}

impl Drop for Watermark {
    fn drop(&mut self) {
        if let Some(obs) = SHOWN.lock().take() {
            let _ = WORKER.send(Job::Hide(obs));
        }
    }
}

/// Call before the process exits: hides a watermark that is still on (exiting skips `Drop`) and
/// waits for OBS, at most 5 s.
pub fn finish() {
    drop(Watermark);
    let (tx, rx) = mpsc::channel();
    let _ = WORKER.send(Job::Done(tx));
    let _ = rx.recv_timeout(Duration::from_secs(5));
}

type Ws = WebSocket<TcpStream>;

/// None when OBS is not running or its websocket server is off: nothing to do then.
fn connect(obs: &Obs) -> Result<Option<Ws>> {
    let addr = &obs.addr;
    let Some(tcp) = addr
        .to_socket_addrs()
        .with_context(|| format!("OBS address {addr}"))?
        .find_map(|a| TcpStream::connect_timeout(&a, Duration::from_secs(1)).ok())
    else {
        return Ok(None);
    };
    tcp.set_read_timeout(Some(Duration::from_secs(2)))?;
    let (mut ws, _) = tungstenite::client(format!("ws://{addr}"), tcp)?;
    identify(&mut ws, &obs.password)?;
    Ok(Some(ws))
}

/// Hides the source in every scene: the user may have switched scenes during the call.
fn hide(obs: &Obs) -> Result<()> {
    let Some(mut ws) = connect(obs)? else { return Ok(()) };
    let scenes = must(&mut ws, "GetSceneList", json!({}))?;
    for scene in scenes["scenes"].as_array().into_iter().flatten() {
        let name = scene["sceneName"].as_str().unwrap_or_default();
        if let Err(e) = hide_in(&mut ws, name) {
            eprintln!("obs watermark: scene {name}: {e:#}");
            // The connection failed; the other scenes get a new one.
            match connect(obs)? {
                Some(new) => ws = new,
                None => return Ok(()),
            }
        }
    }
    Ok(())
}

/// Hides every copy of the source in `scene`. An error means the connection is unusable; what OBS
/// refuses is only logged.
fn hide_in(ws: &mut Ws, scene: &str) -> Result<()> {
    let items = match request(ws, "GetSceneItemList", json!({"sceneName": scene}))? {
        Ok(d) => d,
        Err(e) => {
            eprintln!("obs watermark: {e}");
            return Ok(());
        }
    };
    for item in items["sceneItems"].as_array().into_iter().flatten() {
        if item["sourceName"] != SOURCE {
            continue;
        }
        let off = json!({"sceneName": scene, "sceneItemId": item["sceneItemId"], "sceneItemEnabled": false});
        if let Err(e) = request(ws, "SetSceneItemEnabled", off)? {
            eprintln!("obs watermark: {e}");
        }
    }
    Ok(())
}

/// Enables the source in the current scene, adding it there (and creating it on first use) if missing.
fn show(obs: &Obs) -> Result<()> {
    let Some(mut ws) = connect(obs)? else { return Ok(()) };
    let ws = &mut ws;
    let text = &obs.text;
    let current = must(ws, "GetCurrentProgramScene", json!({}))?;
    let scene = current["currentProgramSceneName"]
        .as_str()
        .context("no current scene")?;
    let find = json!({"sceneName": scene, "sourceName": SOURCE});
    if let Ok(item) = request(ws, "GetSceneItemId", find)? {
        let id = &item["sceneItemId"];
        must(
            ws,
            "SetSceneItemEnabled",
            json!({"sceneName": scene, "sceneItemId": id, "sceneItemEnabled": true}),
        )?;
        return Ok(());
    }
    let add = json!({"sceneName": scene, "sourceName": SOURCE, "sceneItemEnabled": true});
    if request(ws, "CreateSceneItem", add)?.is_ok() {
        must(
            ws,
            "SetInputSettings",
            json!({"inputName": SOURCE, "inputSettings": {"text": text}}),
        )?;
        return Ok(());
    }
    let settings = json!({
        "text": text,
        "font": {"face": "Helvetica", "size": 48, "style": "Bold", "flags": 1},
        "outline": true,
        "drop_shadow": true,
    });
    must(
        ws,
        "CreateInput",
        json!({"sceneName": scene, "inputName": SOURCE, "inputKind": TEXT_KIND, "inputSettings": settings, "sceneItemEnabled": true}),
    )?;
    Ok(())
}

fn identify(ws: &mut Ws, password: &str) -> Result<()> {
    let hello = recv(ws)?;
    let mut d = json!({"rpcVersion": 1, "eventSubscriptions": 0});
    if let Some(auth) = hello["d"].get("authentication") {
        ensure!(
            !password.is_empty(),
            "OBS asks for a password: set MERKWERK_OBS_PASSWORD"
        );
        let (challenge, salt) = (
            auth["challenge"].as_str().unwrap_or_default(),
            auth["salt"].as_str().unwrap_or_default(),
        );
        d["authentication"] = auth_string(password, salt, challenge).into();
    }
    ws.send(Message::text(json!({"op": 1, "d": d}).to_string()))?;
    ensure!(recv(ws)?["op"] == 2, "OBS refused the connection (wrong password?)");
    Ok(())
}

/// obs-websocket v5: base64(sha256(base64(sha256(password + salt)) + challenge)).
fn auth_string(password: &str, salt: &str, challenge: &str) -> String {
    let secret = B64.encode(Sha256::digest(format!("{password}{salt}")));
    B64.encode(Sha256::digest(format!("{secret}{challenge}")))
}

/// One request; its responseData, or OBS's reason for refusing it. The outer error means the
/// connection failed: drop it.
fn request(ws: &mut Ws, kind: &str, data: Value) -> Result<Result<Value, String>> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed).to_string();
    ws.send(Message::text(
        json!({"op": 6, "d": {"requestType": kind, "requestId": id, "requestData": data}}).to_string(),
    ))?;
    loop {
        let msg = recv(ws)?;
        let d = &msg["d"];
        if msg["op"] != 7 || d["requestId"] != id.as_str() {
            continue;
        }
        if d["requestStatus"]["result"] != true {
            return Ok(Err(format!("{kind}: {}", d["requestStatus"])));
        }
        return Ok(Ok(d["responseData"].clone()));
    }
}

/// A request OBS has to accept.
fn must(ws: &mut Ws, kind: &str, data: Value) -> Result<Value> {
    request(ws, kind, data)?.map_err(|e| anyhow!(e))
}

fn recv(ws: &mut Ws) -> Result<Value> {
    loop {
        if let Message::Text(t) = ws.read()? {
            return Ok(serde_json::from_str(&t)?);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        net::TcpListener,
        sync::{Arc, Mutex},
        time::Instant,
    };

    /// (scene, item id, source name, enabled)
    type Items = Vec<(&'static str, u64, &'static str, bool)>;

    /// A fake OBS with a password. Its current scene is "Cam", every reply follows a stale one, the
    /// scene "Locked" refuses changes, "Broken" drops the connection, and creating takes a while.
    fn fake_obs(items: Items) -> (Obs, Arc<Mutex<Items>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        // A hostname, not an IP address.
        let addr = format!("localhost:{}", listener.local_addr().unwrap().port());
        let items = Arc::new(Mutex::new(items));
        let shared = items.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut ws = tungstenite::accept(stream.unwrap()).unwrap();
                serve(&mut ws, &items);
            }
        });
        let (password, text) = ("pw".into(), "hi".into());
        (Obs { addr, password, text }, shared)
    }

    fn serve(ws: &mut Ws, items: &Mutex<Items>) {
        let send = |ws: &mut Ws, v: Value| ws.send(Message::text(v.to_string())).unwrap();
        let auth = json!({"challenge": "c", "salt": "s"});
        send(ws, json!({"op": 0, "d": {"rpcVersion": 1, "authentication": auth}}));
        let hello = recv(ws).unwrap();
        assert_eq!(hello["d"]["authentication"], auth_string("pw", "s", "c"));
        send(ws, json!({"op": 2, "d": {}}));
        while let Ok(req) = recv(ws) {
            let (kind, data) = (req["d"]["requestType"].as_str().unwrap(), &req["d"]["requestData"]);
            let scene = data["sceneName"].as_str().unwrap_or_default();
            if kind == "CreateInput" {
                std::thread::sleep(Duration::from_millis(300));
            }
            let mut items = items.lock().unwrap();
            let reply = match kind {
                "GetCurrentProgramScene" => Some(json!({"currentProgramSceneName": "Cam"})),
                "GetSceneList" => {
                    let scenes = ["Broken", "Locked", "Cam", "Other"].map(|s| json!({"sceneName": s}));
                    Some(json!({"scenes": scenes}))
                }
                "GetSceneItemId" => items
                    .iter()
                    .find(|i| i.0 == scene && i.2 == data["sourceName"])
                    .map(|i| json!({"sceneItemId": i.1})),
                "GetSceneItemList" => {
                    let found = items.iter().filter(|i| i.0 == scene);
                    let found: Vec<_> = found.map(|i| json!({"sceneItemId": i.1, "sourceName": i.2})).collect();
                    Some(json!({"sceneItems": found}))
                }
                "SetSceneItemEnabled" if scene == "Broken" => return,
                "SetSceneItemEnabled" => items
                    .iter_mut()
                    .find(|i| i.0 == scene && i.1 == data["sceneItemId"] && scene != "Locked")
                    .map(|i| {
                        i.3 = data["sceneItemEnabled"] == true;
                        Value::Null
                    }),
                "CreateInput" => {
                    items.push(("Cam", 7, SOURCE, true));
                    Some(json!({"sceneItemId": 7}))
                }
                _ => None,
            };
            let stale = json!({"sceneItemId": 99, "currentProgramSceneName": "Old", "scenes": [], "sceneItems": []});
            send(
                ws,
                json!({"op": 7, "d": {"requestId": "old", "requestStatus": {"result": true}, "responseData": stale}}),
            );
            let status = json!({"result": reply.is_some()});
            send(
                ws,
                json!({"op": 7, "d": {"requestId": req["d"]["requestId"], "requestStatus": status, "responseData": reply}}),
            );
        }
    }

    #[test]
    fn creates_hides_and_shows_again() {
        let (obs, items) = fake_obs(vec![]);
        for (job, on) in [(show as fn(&Obs) -> _, true), (hide, false), (show, true)] {
            job(&obs).unwrap();
            assert_eq!(*items.lock().unwrap(), [("Cam", 7, SOURCE, on)]);
        }
    }

    /// Every copy goes, also in the scenes after one that refuses or drops the connection; other
    /// sources stay.
    #[test]
    fn hides_every_copy_in_every_scene() {
        let (obs, items) = fake_obs(vec![
            ("Broken", 1, SOURCE, true),
            ("Locked", 2, SOURCE, true),
            ("Cam", 3, SOURCE, true),
            ("Cam", 4, "Camera", true),
            ("Cam", 5, SOURCE, true),
            ("Other", 6, SOURCE, true),
        ]);
        hide(&obs).unwrap();
        let on: Vec<_> = items.lock().unwrap().iter().filter(|i| i.3).map(|i| i.1).collect();
        assert_eq!(on, [1, 2, 4]);
    }

    /// A recording that fails at once, or an app that quits while recording: neither leaves the
    /// watermark on, and neither waits for OBS on the recording thread.
    #[test]
    fn finish_leaves_nothing_on() {
        for quit in [false, true] {
            let (obs, items) = fake_obs(vec![]);
            let start = Instant::now();
            let watermark = Watermark::show(obs);
            if quit {
                std::mem::forget(watermark);
            } else {
                drop(watermark);
            }
            assert!(start.elapsed() < Duration::from_millis(200));
            finish();
            assert_eq!(*items.lock().unwrap(), [("Cam", 7, SOURCE, false)]);
        }
    }

    #[test]
    fn no_obs_is_fine() {
        // Port 1: a just-freed port could already belong to another test.
        let addr = "127.0.0.1:1".to_string();
        let (password, text) = Default::default();
        show(&Obs { addr, password, text }).unwrap();
    }
}
