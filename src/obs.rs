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

/// The OBS source merkwerk shows and hides; move or restyle it in OBS, merkwerk only sets its text.
const SOURCE: &str = "merkwerk";
#[cfg(windows)]
const TEXT_KIND: &str = "text_gdiplus_v3";
#[cfg(not(windows))]
const TEXT_KIND: &str = "text_ft2_source_v2";
/// Between attempts to hide a watermark while OBS can't be reached.
const RETRY: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 10_000 });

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
/// for neither. A watermark OBS showed is hidden again even if OBS is away when the recording ends:
/// it saves the source as visible, so it would be back in the next, unrecorded call.
static WORKER: LazyLock<Sender<Job>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut visible = false;
        let mut retry: Option<Obs> = None;
        loop {
            let job = match &retry {
                Some(obs) => rx.recv_timeout(RETRY).unwrap_or_else(|_| Job::Hide(obs.clone())),
                None => match rx.recv() {
                    Ok(job) => job,
                    Err(_) => return,
                },
            };
            let res = match job {
                Job::Show(obs) => {
                    retry = None;
                    show(&obs).map(|reached| visible |= reached)
                }
                Job::Hide(obs) => {
                    let res = hide(&obs);
                    visible &= !matches!(res, Ok(true));
                    retry = visible.then_some(obs);
                    res.map(|_| ())
                }
                Job::Done(_) => Ok(()),
            };
            if let Err(e) = res {
                eprintln!("obs watermark: {e:#}");
            }
        }
    });
    tx
});

#[derive(Default)]
struct State {
    /// Where the watermark was shown and still has to be hidden.
    shown: Option<Obs>,
    /// The process is exiting: nothing may be shown anymore.
    closing: bool,
}

/// Jobs are queued while holding this, so a recording that starts during a quit can't slip its show
/// in behind the hide.
static STATE: LazyLock<Shared<State>> = LazyLock::new(Default::default);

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
        let mut state = STATE.lock();
        if !state.closing {
            state.shown = Some(obs.clone());
            let _ = WORKER.send(Job::Show(obs));
        }
        Watermark
    }
}

impl Drop for Watermark {
    fn drop(&mut self) {
        let mut state = STATE.lock();
        if let Some(obs) = state.shown.take() {
            let _ = WORKER.send(Job::Hide(obs));
        }
    }
}

/// Call before the process exits: hides a watermark that is still on (exiting skips `Drop`) and
/// waits for OBS, at most 5 s.
pub fn finish() {
    STATE.lock().closing = true;
    drop(Watermark);
    wait();
}

/// Waits until the worker did everything queued so far, at most 5 s.
fn wait() {
    let (tx, rx) = mpsc::channel();
    let _ = WORKER.send(Job::Done(tx));
    let _ = rx.recv_timeout(Duration::from_secs(5));
}

type Ws = WebSocket<TcpStream>;

/// None when OBS is not running or its websocket server is off.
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

/// Hides the source in every scene: the user may have switched scenes during the call. False when
/// OBS can't be reached.
fn hide(obs: &Obs) -> Result<bool> {
    let Some(mut ws) = connect(obs)? else { return Ok(false) };
    let scenes = must(&mut ws, "GetSceneList", json!({}))?;
    let mut res = Ok(true);
    for scene in scenes["scenes"].as_array().into_iter().flatten() {
        let name = scene["sceneName"].as_str().unwrap_or_default();
        // Once more over a new connection when the first one fails; then on to the other scenes.
        for last in [false, true] {
            let Err(e) = toggle(&mut ws, name, false) else { break };
            let Some(new) = connect(obs)? else { return Ok(false) };
            ws = new;
            if last {
                res = Err(e.context(format!("scene {name}")));
            }
        }
    }
    res
}

/// Turns every copy of the source in `scene` on or off, also inside groups; returns how many there
/// are. An error means the connection is unusable; what OBS refuses is only logged.
fn toggle(ws: &mut Ws, scene: &str, on: bool) -> Result<usize> {
    let mut found = 0;
    let mut todo = vec![("GetSceneItemList", scene.to_string())];
    while let Some((list, parent)) = todo.pop() {
        let items = request(ws, list, json!({"sceneName": parent}))?.unwrap_or_else(|e| {
            eprintln!("obs watermark: {e}");
            Value::Null
        });
        for item in items["sceneItems"].as_array().into_iter().flatten() {
            let name = item["sourceName"].as_str().unwrap_or_default();
            if item["isGroup"] == true {
                todo.push(("GetGroupSceneItemList", name.to_string()));
            } else if name == SOURCE {
                found += 1;
                let set = json!({"sceneName": parent, "sceneItemId": item["sceneItemId"], "sceneItemEnabled": on});
                if let Err(e) = request(ws, "SetSceneItemEnabled", set)? {
                    eprintln!("obs watermark: {e}");
                }
            }
        }
    }
    Ok(found)
}

/// Enables the source in the current scene and sets its text, adding it there (and creating it on
/// first use) if missing. False when OBS can't be reached.
fn show(obs: &Obs) -> Result<bool> {
    let Some(mut ws) = connect(obs)? else { return Ok(false) };
    let ws = &mut ws;
    let text = &obs.text;
    let current = must(ws, "GetCurrentProgramScene", json!({}))?;
    let scene = current["currentProgramSceneName"]
        .as_str()
        .context("no current scene")?;
    let add = json!({"sceneName": scene, "sourceName": SOURCE, "sceneItemEnabled": true});
    if toggle(ws, scene, true)? > 0 || request(ws, "CreateSceneItem", add)?.is_ok() {
        must(
            ws,
            "SetInputSettings",
            json!({"inputName": SOURCE, "inputSettings": {"text": text}}),
        )?;
        return Ok(true);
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
    Ok(true)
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
    use std::{net::TcpListener, sync::Arc, time::Instant};

    /// A fake OBS with a password; its current scene is "Cam". Every reply follows a stale one.
    /// Changes: "Locked" refuses them, "Broken" drops the connection, "Flaky" does so once.
    /// Creating the source takes a while.
    #[derive(Default)]
    struct Fake {
        /// (scene or group, item id, source name, enabled); the source "Group" is a group.
        items: Vec<(&'static str, u64, &'static str, bool)>,
        text: String,
        flaked: bool,
        /// Drops new connections.
        down: bool,
    }

    impl Fake {
        /// None when OBS refuses the request.
        fn reply(&mut self, kind: &str, data: &Value) -> Option<Value> {
            let scene = data["sceneName"].as_str().unwrap_or_default();
            match kind {
                "GetCurrentProgramScene" => Some(json!({"currentProgramSceneName": "Cam"})),
                "GetSceneList" => {
                    let scenes = ["Broken", "Flaky", "Locked", "Cam", "Other"];
                    Some(json!({"scenes": scenes.map(|s| json!({"sceneName": s}))}))
                }
                "GetSceneItemList" | "GetGroupSceneItemList" => {
                    let here = self.items.iter().filter(|i| i.0 == scene);
                    let here = here.map(|i| json!({"sceneItemId": i.1, "sourceName": i.2, "isGroup": i.2 == "Group"}));
                    let right_kind = (scene == "Group") == (kind == "GetGroupSceneItemList");
                    right_kind.then(|| json!({"sceneItems": here.collect::<Vec<_>>()}))
                }
                "SetSceneItemEnabled" if scene != "Locked" => {
                    let mut items = self.items.iter_mut();
                    let item = items.find(|i| i.0 == scene && data["sceneItemId"] == i.1)?;
                    item.3 = data["sceneItemEnabled"] == true;
                    Some(Value::Null)
                }
                "CreateInput" => {
                    self.items.push(("Cam", 7, SOURCE, true));
                    self.text = data["inputSettings"]["text"].as_str()?.into();
                    Some(json!({"sceneItemId": 7}))
                }
                "SetInputSettings" => {
                    self.text = data["inputSettings"]["text"].as_str()?.into();
                    Some(Value::Null)
                }
                _ => None,
            }
        }

        /// Ids of the enabled items.
        fn on(&self) -> Vec<u64> {
            self.items.iter().filter(|i| i.3).map(|i| i.1).collect()
        }
    }

    fn fake_obs(items: Vec<(&'static str, u64, &'static str, bool)>) -> (Obs, Arc<Shared<Fake>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        // A hostname, not an IP address.
        let addr = format!("localhost:{}", listener.local_addr().unwrap().port());
        let fake = Arc::new(Shared::default());
        fake.set(Fake {
            items,
            ..Default::default()
        });
        let shared = fake.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if !fake.lock().down {
                    serve(&mut tungstenite::accept(stream.unwrap()).unwrap(), &fake);
                }
            }
        });
        let (password, text) = ("pw".into(), "hi".into());
        (Obs { addr, password, text }, shared)
    }

    fn serve(ws: &mut Ws, fake: &Shared<Fake>) {
        let send = |ws: &mut Ws, v: Value| ws.send(Message::text(v.to_string())).unwrap();
        let auth = json!({"challenge": "c", "salt": "s"});
        send(ws, json!({"op": 0, "d": {"rpcVersion": 1, "authentication": auth}}));
        let hello = recv(ws).unwrap();
        assert_eq!(hello["d"]["authentication"], auth_string("pw", "s", "c"));
        send(ws, json!({"op": 2, "d": {}}));
        while let Ok(req) = recv(ws) {
            let (kind, data) = (req["d"]["requestType"].as_str().unwrap(), &req["d"]["requestData"]);
            if kind == "CreateInput" {
                std::thread::sleep(Duration::from_millis(300));
            }
            let reply = {
                let mut fake = fake.lock();
                if kind == "SetSceneItemEnabled"
                    && (data["sceneName"] == "Broken"
                        || data["sceneName"] == "Flaky" && !std::mem::replace(&mut fake.flaked, true))
                {
                    return;
                }
                fake.reply(kind, data)
            };
            let stale = json!({"currentProgramSceneName": "Old", "scenes": [], "sceneItems": []});
            for (id, ok, data) in [
                (&json!("old"), true, Some(stale)),
                (&req["d"]["requestId"], reply.is_some(), reply),
            ] {
                send(
                    ws,
                    json!({"op": 7, "d": {"requestId": id, "requestStatus": {"result": ok}, "responseData": data}}),
                );
            }
        }
    }

    #[test]
    fn creates_hides_and_shows_again_with_new_text() {
        let (mut obs, fake) = fake_obs(vec![]);
        assert!(show(&obs).unwrap());
        assert_eq!(fake.lock().on(), [7]);
        assert_eq!(fake.lock().text, "hi");
        assert!(hide(&obs).unwrap());
        assert!(fake.lock().on().is_empty());
        obs.text = "new".into();
        assert!(show(&obs).unwrap());
        assert_eq!(fake.lock().on(), [7]);
        assert_eq!(fake.lock().text, "new");
    }

    /// Every copy goes, also in a group and in the scenes after one that refuses or drops the
    /// connection; other sources stay.
    #[test]
    fn hides_every_copy_in_every_scene() {
        let (obs, fake) = fake_obs(vec![
            ("Broken", 1, SOURCE, true),
            ("Flaky", 2, SOURCE, true),
            ("Locked", 3, SOURCE, true),
            ("Cam", 4, SOURCE, true),
            ("Cam", 5, "Camera", true),
            ("Cam", 6, "Group", true),
            ("Group", 7, SOURCE, true),
            ("Group", 8, "Logo", true),
            ("Cam", 9, SOURCE, true),
            ("Other", 10, SOURCE, true),
        ]);
        assert!(hide(&obs).is_err(), "the broken scene has to be tried again");
        assert_eq!(fake.lock().on(), [1, 3, 5, 6, 8]);
        // The next recording turns the copies in the current scene on again instead of adding one.
        show(&obs).unwrap();
        assert_eq!(fake.lock().on(), [1, 3, 4, 5, 6, 7, 8, 9]);
    }

    /// The worker and its state are shared by the process, so this is one test.
    #[test]
    fn nothing_stays_on() {
        // A recording that fails at once; it doesn't wait for OBS.
        let (obs, fake) = fake_obs(vec![]);
        let start = Instant::now();
        drop(Watermark::show(obs.clone()));
        assert!(start.elapsed() < Duration::from_millis(200));
        wait();
        assert_eq!(fake.lock().items, [("Cam", 7, SOURCE, false)]);

        // OBS is away when the recording ends: hidden once it is back.
        let watermark = Watermark::show(obs.clone());
        wait();
        fake.lock().down = true;
        drop(watermark);
        wait();
        assert_eq!(fake.lock().on(), [7]);
        fake.lock().down = false;
        while !fake.lock().on().is_empty() {
            assert!(start.elapsed() < Duration::from_secs(20), "never hidden");
            std::thread::sleep(Duration::from_millis(20));
        }

        // Quit while recording skips `Drop`; a recording that starts meanwhile shows nothing.
        std::mem::forget(Watermark::show(obs.clone()));
        finish();
        assert!(fake.lock().on().is_empty());
        std::mem::forget(Watermark::show(obs));
        wait();
        assert!(fake.lock().on().is_empty());
    }

    #[test]
    fn no_obs_is_fine() {
        // Port 1: a just-freed port could already belong to another test.
        let addr = "127.0.0.1:1".to_string();
        let (password, text) = Default::default();
        assert!(!show(&Obs { addr, password, text }).unwrap());
    }
}
