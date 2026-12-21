//! "merkwerk is transcribing" over your camera, through OBS: while a recording runs, merkwerk
//! shows a text source named `merkwerk` in OBS's current scene and hides it when the recording
//! ends, so people who see you through OBS Virtual Camera know the call is transcribed.
//! Talks obs-websocket v5 (built into OBS 28+, Tools → WebSocket Server Settings). Without OBS
//! nothing happens; the recording never waits for it.

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{net::TcpStream, time::Duration};
use tungstenite::{Message, WebSocket};

/// The OBS source merkwerk shows and hides; move or restyle it in OBS, merkwerk only toggles it.
const SOURCE: &str = "merkwerk";
#[cfg(windows)]
const TEXT_KIND: &str = "text_gdiplus_v3";
#[cfg(not(windows))]
const TEXT_KIND: &str = "text_ft2_source_v2";

/// Shows the watermark now and hides it when dropped, also when the recording fails.
pub struct Watermark {
    addr: String,
    password: String,
    text: String,
}

impl Watermark {
    /// None when the watermark is off in the menu.
    pub fn on(cfg: &crate::config::Config) -> Option<Self> {
        let w = Watermark {
            addr: cfg.obs_addr(),
            password: cfg.obs_password(),
            text: cfg.watermark_text(),
        };
        cfg.watermark().then(|| {
            w.set(true);
            w
        })
    }

    fn set(&self, on: bool) {
        // ponytail: one thread per toggle; a hide could overtake a slow show only if OBS takes >2s.
        let (addr, password, text) = (self.addr.clone(), self.password.clone(), self.text.clone());
        std::thread::spawn(move || {
            if let Err(e) = set(&addr, &password, &text, on) {
                eprintln!("obs watermark: {e:#}");
            }
        });
    }
}

impl Drop for Watermark {
    fn drop(&mut self) {
        self.set(false);
    }
}

type Ws = WebSocket<TcpStream>;

fn set(addr: &str, password: &str, text: &str, on: bool) -> Result<()> {
    let tcp = match TcpStream::connect_timeout(&addr.parse()?, Duration::from_secs(1)) {
        Ok(t) => t,
        Err(_) => return Ok(()), // OBS not running or its websocket server off: nothing to do.
    };
    tcp.set_read_timeout(Some(Duration::from_secs(2)))?;
    let (mut ws, _) = tungstenite::client(format!("ws://{addr}"), tcp)?;
    identify(&mut ws, password)?;
    if on {
        let scene = request(&mut ws, "GetCurrentProgramScene", json!({}))?["currentProgramSceneName"]
            .as_str()
            .context("no current scene")?
            .to_string();
        show(&mut ws, &scene, text)
    } else {
        // Every scene: the user may have switched scenes during the call.
        for scene in request(&mut ws, "GetSceneList", json!({}))?["scenes"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let name = scene["sceneName"].as_str().unwrap_or_default();
            if let Ok(item) = request(
                &mut ws,
                "GetSceneItemId",
                json!({"sceneName": name, "sourceName": SOURCE}),
            ) {
                let id = &item["sceneItemId"];
                request(
                    &mut ws,
                    "SetSceneItemEnabled",
                    json!({"sceneName": name, "sceneItemId": id, "sceneItemEnabled": false}),
                )?;
            }
        }
        Ok(())
    }
}

/// Enables the source in `scene` and sets its text, adding it there (and creating it on first use) if missing.
fn show(ws: &mut Ws, scene: &str, text: &str) -> Result<()> {
    if let Ok(item) = request(ws, "GetSceneItemId", json!({"sceneName": scene, "sourceName": SOURCE})) {
        let id = &item["sceneItemId"];
        request(
            ws,
            "SetSceneItemEnabled",
            json!({"sceneName": scene, "sceneItemId": id, "sceneItemEnabled": true}),
        )?;
        return Ok(());
    }
    let add = json!({"sceneName": scene, "sourceName": SOURCE, "sceneItemEnabled": true});
    if request(ws, "CreateSceneItem", add).is_ok() {
        request(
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
    request(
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

/// One request; its responseData, or an error when OBS says it failed.
fn request(ws: &mut Ws, kind: &str, data: Value) -> Result<Value> {
    ws.send(Message::text(
        json!({"op": 6, "d": {"requestType": kind, "requestId": kind, "requestData": data}}).to_string(),
    ))?;
    loop {
        let msg = recv(ws)?;
        if msg["op"] != 7 {
            continue;
        }
        let d = &msg["d"];
        if d["requestStatus"]["result"] != true {
            bail!("{kind}: {}", d["requestStatus"]);
        }
        return Ok(d.get("responseData").cloned().unwrap_or(Value::Null));
    }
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
    use std::net::TcpListener;

    /// A fake OBS with a password and an empty scene: the first recording creates the source,
    /// the end of the recording hides it, the next one enables it again.
    #[test]
    fn shows_and_hides_the_source() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let mut exists = false;
            let mut seen = vec![];
            for stream in listener.incoming().take(3) {
                let mut ws = tungstenite::accept(stream.unwrap()).unwrap();
                let auth = json!({"challenge": "c", "salt": "s"});
                ws.send(Message::text(
                    json!({"op": 0, "d": {"rpcVersion": 1, "authentication": auth}}).to_string(),
                ))
                .unwrap();
                let id = recv(&mut ws).unwrap();
                assert_eq!(id["d"]["authentication"], auth_string("pw", "s", "c"));
                ws.send(Message::text(json!({"op": 2, "d": {}}).to_string())).unwrap();
                while let Ok(req) = recv(&mut ws) {
                    let kind = req["d"]["requestType"].as_str().unwrap().to_string();
                    let (ok, data) = match kind.as_str() {
                        "GetCurrentProgramScene" => (true, json!({"currentProgramSceneName": "Cam"})),
                        "GetSceneList" => (true, json!({"scenes": [{"sceneName": "Cam"}]})),
                        "GetSceneItemId" => (exists, json!({"sceneItemId": 7})),
                        "CreateSceneItem" => (false, json!({})),
                        "CreateInput" => {
                            exists = true;
                            (true, json!({}))
                        }
                        _ => (true, json!({})),
                    };
                    seen.push(format!("{kind} {}", req["d"]["requestData"]["sceneItemEnabled"]));
                    let status = json!({"result": ok, "code": if ok { 100 } else { 600 }});
                    let resp =
                        json!({"op": 7, "d": {"requestType": kind, "requestStatus": status, "responseData": data}});
                    ws.send(Message::text(resp.to_string())).unwrap();
                }
            }
            seen
        });
        for on in [true, false, true] {
            set(&addr, "pw", "hi", on).unwrap();
        }
        let seen = server.join().unwrap();
        let toggles: Vec<_> = seen.iter().filter(|s| !s.ends_with("null")).cloned().collect();
        assert_eq!(
            toggles,
            [
                "CreateSceneItem true",
                "CreateInput true",
                "SetSceneItemEnabled false",
                "SetSceneItemEnabled true"
            ]
        );
    }

    #[test]
    fn no_obs_is_fine() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        set(&port.to_string(), "", "hi", true).unwrap();
    }
}
