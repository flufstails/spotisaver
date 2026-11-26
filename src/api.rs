use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_util::StreamExt;
use regex::Regex;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderName, REFERER};
use reqwest::{Client, Response, StatusCode};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

const BASE: &str = "https://spotisaver.net";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Spotify { kind: String, id: String },
    Url(String),
}

pub fn parse_target(raw: &str) -> Result<Target> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("empty link");
    }

    static URL_RE: OnceLock<Regex> = OnceLock::new();
    static URI_RE: OnceLock<Regex> = OnceLock::new();
    static ID_RE: OnceLock<Regex> = OnceLock::new();

    let url_re = URL_RE.get_or_init(|| {
        Regex::new(r"spotify\.com/(?:intl-[a-z-]+/)?(playlist|track|album|artist|show|episode)/([A-Za-z0-9]+)").unwrap()
    });
    let uri_re = URI_RE.get_or_init(|| {
        Regex::new(r"(?i)^spotify:(playlist|track|album|artist|show|episode):([A-Za-z0-9]{22})$").unwrap()
    });
    let id_re = ID_RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9]{22}$").unwrap());

    if let Some(c) = url_re.captures(s) {
        return Ok(Target::Spotify { kind: c[1].to_lowercase(), id: c[2].into() });
    }
    if let Some(c) = uri_re.captures(s) {
        return Ok(Target::Spotify { kind: c[1].to_lowercase(), id: c[2].into() });
    }
    if id_re.is_match(s) {
        return Ok(Target::Spotify { kind: "playlist".into(), id: s.into() });
    }
    Ok(Target::Url(s.into()))
}

#[derive(Debug, Clone)]
pub struct PageCfg {
    pub sig_enabled: bool,
    pub sig_endpoint: String,
    pub tok_endpoint: String,
    pub req_token: String,
    pub token_param: String,
    pub ctx_param: String,
    pub action_param: String,
    pub sig_header: String,
    pub exp_header: String,
    pub actions: HashMap<String, String>,
    pub user_ip: String,
    pub turnstile_on: bool,
}

impl PageCfg {
    pub fn from_html(html: &str) -> Result<Self> {
        let turnstile_on = Regex::new(r"requiresVerification:\s*(true|false)")
            .unwrap()
            .captures(html)
            .and_then(|c| c.get(1))
            .is_some_and(|m| m.as_str() == "true");

        let user_ip = Regex::new(r#"const\s+user_ip\s*=\s*"([^"]*)""#)
            .unwrap()
            .captures(html)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();

        let block = Regex::new(r"(?s)const\s+playlistRequestSignature\s*=\s*\{(.*?)\};")
            .unwrap()
            .captures(html)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
            .context("couldn't find playlistRequestSignature in html")?;

        let sig_enabled = Regex::new(r"enabled:\s*(true|false)")
            .unwrap()
            .captures(block)
            .and_then(|c| c.get(1))
            .is_none_or(|m| m.as_str() == "true");

        let sig_endpoint = js_str(block, "endpoint").unwrap_or_else(|| "/api/get_signature.php".into());
        let tok_endpoint = js_str(block, "tokenEndpoint").unwrap_or_else(|| "/api/get_request_token.php".into());
        let req_token = js_str(block, "requestToken").context("missing requestToken")?;

        // wire names rotate on deploys so pull them straight from the page
        let wire_raw = slice_json_obj(block, "wire:").context("missing wire json")?;
        let wire: Value = serde_json::from_str(wire_raw).context("bad wire json")?;

        let mut actions = HashMap::new();
        if let Some(obj) = wire["actions"].as_object() {
            for (k, v) in obj {
                if let Some(val) = v.as_str() {
                    actions.insert(k.clone(), val.to_string());
                }
            }
        }

        Ok(Self {
            sig_enabled,
            sig_endpoint,
            tok_endpoint,
            req_token,
            token_param: wire["token_param"].as_str().context("missing token_param")?.into(),
            ctx_param: wire["ctx_param"].as_str().context("missing ctx_param")?.into(),
            action_param: wire["action_param"].as_str().context("missing action_param")?.into(),
            sig_header: wire["sig_header"].as_str().context("missing sig_header")?.into(),
            exp_header: wire["exp_header"].as_str().context("missing exp_header")?.into(),
            actions,
            user_ip,
            turnstile_on,
        })
    }
}

fn js_str(s: &str, key: &str) -> Option<String> {
    let re = Regex::new(&format!(r#"{}:\s*['"]([^'"]*)['"]"#, regex::escape(key))).ok()?;
    re.captures(s)?.get(1).map(|m| m.as_str().to_string())
}

fn slice_json_obj<'a>(s: &'a str, marker: &str) -> Option<&'a str> {
    let at = s.find(marker)?;
    let rest = &s[at + marker.len()..];
    let start = rest.find('{')?;
    let slice = &rest[start..];

    let mut depth = 0usize;
    let mut in_str = false;
    let mut esc = false;
    for (i, ch) in slice.char_indices() {
        if in_str {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&slice[..i + ch.len_utf8()]);
                }
            }
            _ => {}
        }
    }
    None
}

pub struct Scraper {
    http: Client,
    lang: String,
    cfg: Mutex<PageCfg>,
}

impl Scraper {
    pub async fn connect(lang: &str) -> Result<Arc<Self>> {
        let http = Client::builder()
            .user_agent(UA)
            .cookie_store(true)
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(180))
            .build()?;

        let url = format!("{BASE}/{lang}1");
        let html = http
            .get(&url)
            .header(ACCEPT, "text/html,application/xhtml+xml")
            .send()
            .await
            .with_context(|| format!("failed to reach {url}"))?
            .error_for_status()?
            .text()
            .await?;

        if (html.contains("_cf_chl_opt") || html.contains("challenge-platform"))
            && !html.contains("playlistRequestSignature")
        {
            bail!("blocked by cloudflare challenge on {url}");
        }

        let cfg = PageCfg::from_html(&html)?;
        if cfg.turnstile_on {
            bail!("site has turnstile verification turned on right now");
        }

        Ok(Arc::new(Self {
            http,
            lang: lang.to_string(),
            cfg: Mutex::new(cfg),
        }))
    }

    fn referer(&self) -> String {
        format!("{BASE}/{}1", self.lang)
    }

    async fn refresh_token(&self) -> Result<()> {
        let endpoint = self.cfg.lock().await.tok_endpoint.clone();
        let v: Value = self
            .http
            .get(format!("{BASE}{endpoint}"))
            .header(ACCEPT, "application/json")
            .header(REFERER, self.referer())
            .send()
            .await?
            .json()
            .await?;

        let tok = v["request_token"]
            .as_str()
            .filter(|t| v["success"].as_bool() == Some(true) && !t.is_empty())
            .context("couldn't refresh request_token")?
            .to_string();

        self.cfg.lock().await.req_token = tok;
        Ok(())
    }

    async fn sign(&self, action: &str, ctx: &Value) -> Result<Option<(String, String, String, String)>> {
        let mut can_refresh = true;
        loop {
            let cfg = self.cfg.lock().await.clone();
            if !cfg.sig_enabled {
                return Ok(None);
            }
            let alias = cfg.actions.get(action).with_context(|| format!("no wire alias for {action}"))?;
            let b64 = URL_SAFE_NO_PAD.encode(serde_json::to_string(ctx)?.as_bytes());
            let sig_url = format!("{BASE}{}", cfg.sig_endpoint);

            let res = self
                .http
                .get(&sig_url)
                .header(ACCEPT, "application/json")
                .header(REFERER, self.referer())
                .query(&[
                    (cfg.token_param.as_str(), cfg.req_token.as_str()),
                    (cfg.action_param.as_str(), alias.as_str()),
                    (cfg.ctx_param.as_str(), b64.as_str()),
                ])
                .send()
                .await?;

            let status = res.status();
            let text = res.text().await.unwrap_or_default();
            if text.contains("_cf_chl_opt") {
                bail!("cloudflare challenge on {sig_url} ({status})");
            }

            let v: Value = serde_json::from_str(&text)
                .with_context(|| format!("weird signature reply ({status}): {}", cut(&text, 200)))?;

            if status == StatusCode::FORBIDDEN && v["error"].as_str() == Some("signature_rejected") && can_refresh {
                can_refresh = false;
                self.refresh_token().await?;
                continue;
            }
            if !status.is_success() || v["success"].as_bool() != Some(true) {
                bail!("sig rejected ({status}): {}", v["error"].as_str().unwrap_or("unknown"));
            }

            let tok = v["token"].as_str().context("no token in sig reply")?.to_string();
            let exp = match &v["exp"] {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => bail!("missing exp in sig reply"),
            };
            return Ok(Some((cfg.sig_header, tok, cfg.exp_header, exp)));
        }
    }

    pub async fn get_playlist(&self, target: &Target) -> Result<Value> {
        let ctx = match target {
            Target::Spotify { kind, id } => json!({ "id": id, "type": kind, "lang": self.lang }),
            Target::Url(u) => json!({ "url": u, "lang": self.lang }),
        };
        let sig = self.sign("get_playlist", &ctx).await?;

        let mut req = self
            .http
            .get(format!("{BASE}/api/get_playlist.php"))
            .header(ACCEPT, "application/json")
            .header(REFERER, self.referer());

        req = match target {
            Target::Spotify { kind, id } => req.query(&[("id", id.as_str()), ("type", kind.as_str()), ("lang", self.lang.as_str())]),
            Target::Url(u) => req.query(&[("url", u.as_str()), ("lang", self.lang.as_str())]),
        };
        if let Some((sh, sv, eh, ev)) = sig {
            req = req
                .header(HeaderName::from_bytes(sh.as_bytes())?, sv)
                .header(HeaderName::from_bytes(eh.as_bytes())?, ev);
        }

        let res = req.send().await?;
        let status = res.status();
        let body = res.text().await?;
        if body.contains("_cf_chl_opt") {
            bail!("cloudflare blocked /api/get_playlist.php ({status})");
        }
        if !status.is_success() {
            return Err(api_err(status, &body));
        }

        let data: Value = serde_json::from_str(&body)
            .with_context(|| format!("bad json from get_playlist: {}", cut(&body, 250)))?;
        if let Some(e) = data["error"].as_str() {
            bail!("spotisaver error: {e}");
        }
        Ok(data)
    }

    pub async fn download_track(
        &self,
        track: &Value,
        playlist_info: &Value,
        out_dir: &Path,
        force: bool,
    ) -> Result<PathBuf> {
        for attempt in 1..=5 {
            match self.try_track(track, playlist_info, out_dir, force).await {
                Ok(p) => return Ok(p),
                Err(DlErr::Retry(secs, why)) if attempt < 5 => {
                    let wait = secs.clamp(2, 90);
                    eprintln!("  {why}, retrying '{}' in {wait}s...", track_label(track));
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
                Err(DlErr::Retry(_, why)) => bail!("gave up on '{}': {why}", track_label(track)),
                Err(DlErr::Hard(e)) => return Err(e),
            }
        }
        unreachable!()
    }

    async fn try_track(
        &self,
        track: &Value,
        playlist_info: &Value,
        out_dir: &Path,
        force: bool,
    ) -> std::result::Result<PathBuf, DlErr> {
        let mut ctx = Map::new();
        ctx.insert("lang".into(), Value::String(self.lang.clone()));
        if let Some(id) = track_id(track) {
            ctx.insert("id".into(), Value::String(id));
        }
        if let Some(name) = track["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            ctx.insert("name".into(), Value::String(name.into()));
        }
        if let Some(dur) = track["duration_ms"].as_u64() {
            ctx.insert("duration_ms".into(), Value::String(dur.to_string()));
        }

        let sig = self.sign("download_track", &Value::Object(ctx)).await.map_err(DlErr::Hard)?;
        let user_ip = self.cfg.lock().await.user_ip.clone();

        let api_url = format!("{BASE}/api/download_track.php");
        let mut req = self
            .http
            .post(&api_url)
            .header(ACCEPT, "*/*")
            .header(REFERER, self.referer())
            .json(&json!({
                "track": track,
                "playlist_info": playlist_info,
                "download_dir": "downloads",
                "filename_tag": "SPOTISAVER",
                "user_ip": user_ip,
                "is_premium": false,
                "lang": self.lang,
                "direct": true,
            }));

        if let Some((sh, sv, eh, ev)) = sig {
            req = req
                .header(HeaderName::from_bytes(sh.as_bytes()).map_err(|e| DlErr::Hard(e.into()))?, sv)
                .header(HeaderName::from_bytes(eh.as_bytes()).map_err(|e| DlErr::Hard(e.into()))?, ev);
        }

        let res = req.send().await.map_err(|e| DlErr::Hard(e.into()))?;
        let status = res.status();
        if !status.is_success() {
            let body = res.text().await.unwrap_or_default();
            return Err(classify_dl_err(status, &body));
        }

        let ctype = res
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        if ctype.contains("application/json") {
            let text = res.text().await.map_err(|e| DlErr::Hard(e.into()))?;
            let v: Value = serde_json::from_str(&text)
                .with_context(|| format!("bad json from download_track: {}", cut(&text, 200)))
                .map_err(DlErr::Hard)?;

            if let Some(dl_url) = v["download_url"].as_str().filter(|s| !s.is_empty()) {
                let raw_name = v["filename"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{}.mp3", sanitize_filename(&track_label(track))));
                let dest = out_dir.join(with_mp3(&sanitize_filename(&raw_name)));
                if dest.exists() && !force {
                    return Ok(dest);
                }

                // direct node url first, php relay if it complains
                let audio = match self.http.get(dl_url).send().await {
                    Ok(r) if r.status().is_success() => r,
                    _ => {
                        let relay = v.get("relay").filter(|r| !r.is_null())
                            .ok_or_else(|| DlErr::Hard(anyhow!("direct download failed and no relay token")))?;
                        self.http
                            .post(&api_url)
                            .header(REFERER, self.referer())
                            .json(&json!({ "relay": relay }))
                            .send()
                            .await
                            .map_err(|e| DlErr::Hard(e.into()))?
                            .error_for_status()
                            .map_err(|e| DlErr::Hard(e.into()))?
                    }
                };
                save_stream(audio, &dest).await.map_err(DlErr::Hard)?;
                return Ok(dest);
            }

            let msg = v["error"].as_str().or(v["message"].as_str()).unwrap_or("missing download_url");
            return Err(classify_dl_err(status, &json!({ "error": msg }).to_string()));
        }

        let cd_name = res
            .headers()
            .get("content-disposition")
            .and_then(|v| v.to_str().ok())
            .and_then(cd_filename);
        let raw_name = cd_name.unwrap_or_else(|| format!("{}.mp3", sanitize_filename(&track_label(track))));
        let dest = out_dir.join(with_mp3(&sanitize_filename(&raw_name)));
        if dest.exists() && !force {
            return Ok(dest);
        }

        save_stream(res, &dest).await.map_err(DlErr::Hard)?;
        Ok(dest)
    }

    pub async fn download_zip(
        &self,
        playlist_info: &Value,
        tracks: &[Value],
        out_dir: &Path,
        force: bool,
    ) -> Result<PathBuf> {
        let pl_url = playlist_info["external_url"].as_str().unwrap_or("");
        let pl_name = playlist_info["name"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("playlist");
        let dest = out_dir.join(format!("{}.zip", sanitize_filename(pl_name)));
        if dest.exists() && !force {
            return Ok(dest);
        }

        let sig = self
            .sign("download_playlist", &json!({ "url": pl_url, "count": tracks.len().to_string(), "lang": self.lang }))
            .await?;
        let user_ip = self.cfg.lock().await.user_ip.clone();

        let mut req = self
            .http
            .post(format!("{BASE}/api/download_playlist.php"))
            .header(REFERER, self.referer())
            .json(&json!({
                "playlist_url": pl_url,
                "tracks": tracks,
                "playlist_info": playlist_info,
                "user_ip": user_ip,
                "is_premium": false,
                "playlist_name": pl_name,
                "lang": self.lang,
            }));
        if let Some((sh, sv, eh, ev)) = sig {
            req = req
                .header(HeaderName::from_bytes(sh.as_bytes())?, sv)
                .header(HeaderName::from_bytes(eh.as_bytes())?, ev);
        }

        let res = req.send().await?;
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(api_err(status, &body));
        }
        let started: Value = serde_json::from_str(&body)?;
        if started.get("error").is_some_and(|v| !v.is_null()) {
            return Err(api_err(status, &body));
        }
        let task_id = started["task_id"].as_str().context("no task_id returned")?.to_string();
        eprintln!("started zip job {task_id} ({} tracks)", tracks.len());

        let mut first = true;
        loop {
            tokio::time::sleep(Duration::from_secs(if first { 3 } else { 6 })).await;
            first = false;

            let _ = self
                .http
                .post(format!("{BASE}/api/heartbeat.php"))
                .json(&json!({ "task_id": task_id, "action": "heartbeat" }))
                .send()
                .await;

            let st_res = self
                .http
                .get(format!("{BASE}/api/get_download_status.php"))
                .query(&[("task_id", task_id.as_str())])
                .send()
                .await?;
            let code = st_res.status();
            let st_text = st_res.text().await.unwrap_or_default();
            if code == StatusCode::SERVICE_UNAVAILABLE {
                continue;
            }
            if !code.is_success() {
                return Err(api_err(code, &st_text));
            }
            let st: Value = serde_json::from_str(&st_text)?;
            match st["status"].as_str().unwrap_or("") {
                "completed" | "completed_with_errors" | "creating_zip" => break,
                s @ ("failed" | "error" | "cancelled" | "not_found") => {
                    bail!("zip job failed ({s}): {}", st["error"].as_str().unwrap_or(s));
                }
                "queued" => eprintln!("  queued (#{})...", st["queue_position"].as_u64().unwrap_or(0)),
                "downloading" => eprintln!("  progress: {}/{}", st["downloaded_tracks"].as_u64().unwrap_or(0), tracks.len()),
                _ => {}
            }
        }

        let _ = self
            .http
            .post(format!("{BASE}/api/heartbeat.php"))
            .json(&json!({ "task_id": task_id, "action": "complete", "status": "completed" }))
            .send()
            .await;

        eprintln!("packing zip...");
        let zip_url = loop {
            let z_res = self
                .http
                .post(format!("{BASE}/api/create_zip.php"))
                .json(&json!({ "playlist_url": pl_url, "task_id": task_id, "lang": self.lang }))
                .send()
                .await?;
            let code = z_res.status();
            let z_text = z_res.text().await.unwrap_or_default();
            if !code.is_success() {
                return Err(api_err(code, &z_text));
            }
            let z: Value = serde_json::from_str(&z_text)?;
            if let Some(e) = z["error"].as_str() {
                bail!("create_zip failed: {e}");
            }
            if let Some(u) = z["zip_url"].as_str().filter(|s| !s.is_empty()) {
                break if u.starts_with("http") { u.to_string() } else { format!("{BASE}{u}") };
            }
            let z_st = z["status"].as_str().unwrap_or("");
            if matches!(z_st, "failed" | "error" | "not_found" | "cancelled") {
                bail!("zip creation failed ({z_st})");
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        };

        let archive = self.http.get(&zip_url).send().await?.error_for_status()?;
        save_stream(archive, &dest).await?;
        Ok(dest)
    }
}

enum DlErr {
    Retry(u64, String),
    Hard(anyhow::Error),
}

fn classify_dl_err(status: StatusCode, body: &str) -> DlErr {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if v["code"].as_str() == Some("turnstile_required") {
            return DlErr::Hard(anyhow!("turnstile verification required (403)"));
        }
        let err = v["error"].as_str().unwrap_or("");
        if err == "download_cooldown" {
            let secs = v["retry_after"].as_u64().or(v["retry_after_seconds"].as_u64()).unwrap_or(10);
            return DlErr::Retry(secs, "cooldown".into());
        }
        if err.contains("slots_unavailable") || err.to_ascii_lowercase().contains("no available slots") {
            let secs = v["retry_after_seconds"].as_u64().or(v["retry_after"].as_u64()).unwrap_or(15);
            return DlErr::Retry(secs, "slots busy".into());
        }
    }
    DlErr::Hard(api_err(status, body))
}

fn api_err(status: StatusCode, body: &str) -> anyhow::Error {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if v["error"].as_str() == Some("maintenance_mode") {
            let t = v["title"].as_str().unwrap_or("Maintenance");
            let m = v["message"].as_str().unwrap_or("service unavailable");
            return anyhow!("{t}: {m}");
        }
        if let Some(m) = v["user_message"].as_str().or(v["error"].as_str()).or(v["message"].as_str()) {
            return anyhow!("spotisaver ({status}): {m}");
        }
    }
    anyhow!("spotisaver ({status}): {}", cut(body, 250))
}

async fn save_stream(res: Response, dest: &Path) -> Result<()> {
    if let Some(p) = dest.parent() {
        tokio::fs::create_dir_all(p).await?;
    }
    let part = dest.with_file_name(format!(
        ".{}.part",
        dest.file_name().and_then(|n| n.to_str()).unwrap_or("dl")
    ));
    let mut f = tokio::fs::File::create(&part).await?;
    let mut stream = res.bytes_stream();
    let mut n = 0u64;
    while let Some(chunk) = stream.next().await {
        let bytes = chunk?;
        n += bytes.len() as u64;
        f.write_all(&bytes).await?;
    }
    if n == 0 {
        let _ = tokio::fs::remove_file(&part).await;
        bail!("got empty file (0 bytes)");
    }
    f.flush().await?;
    drop(f);
    if dest.exists() {
        let _ = tokio::fs::remove_file(dest).await;
    }
    tokio::fs::rename(&part, dest).await?;
    Ok(())
}

pub fn track_id(t: &Value) -> Option<String> {
    match &t["id"] {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub fn track_label(t: &Value) -> String {
    let title = t["name"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("Unknown track");
    let artists: Vec<&str> = match &t["artists"] {
        Value::Array(arr) => arr.iter().filter_map(|v| v.as_str().map(str::trim)).filter(|s| !s.is_empty()).collect(),
        Value::String(s) if !s.trim().is_empty() => vec![s.trim()],
        _ => Vec::new(),
    };
    if artists.is_empty() {
        title.to_string()
    } else {
        format!("{} - {}", artists.join(", "), title)
    }
}

pub fn sanitize_filename(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            _ => c,
        })
        .collect();
    let out = s.trim().trim_end_matches('.');
    if out.is_empty() { "track".into() } else { out.into() }
}

pub fn cd_filename(header: &str) -> Option<String> {
    static UTF8_RE: OnceLock<Regex> = OnceLock::new();
    static PLAIN_RE: OnceLock<Regex> = OnceLock::new();

    if let Some(c) = UTF8_RE.get_or_init(|| Regex::new(r"(?i)filename\*=UTF-8''([^;]+)").unwrap()).captures(header) {
        let s = pct_decode(c[1].trim());
        if !s.is_empty() {
            return Some(s);
        }
    }
    if let Some(c) = PLAIN_RE.get_or_init(|| Regex::new(r#"(?i)filename="?([^";]+)"?"#).unwrap()).captures(header) {
        let s = c[1].trim();
        if !s.is_empty() {
            return Some(pct_decode(s));
        }
    }
    None
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(h) = std::str::from_utf8(&b[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(h, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn with_mp3(name: &str) -> String {
    if name.to_ascii_lowercase().ends_with(".mp3") {
        name.to_string()
    } else {
        format!("{name}.mp3")
    }
}

fn cut(s: &str, max: usize) -> String {
    let mut it = s.chars();
    let head: String = it.by_ref().take(max).collect();
    if it.next().is_some() { format!("{head}...") } else { head }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_links() {
        assert_eq!(
            parse_target("https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT?si=abc").unwrap(),
            Target::Spotify { kind: "track".into(), id: "4cOdK2wGLETKBW3PvgPWqT".into() }
        );
        assert_eq!(
            parse_target("https://open.spotify.com/intl-id/album/1A2B3C4D5E6F7G8H9I0J1K").unwrap(),
            Target::Spotify { kind: "album".into(), id: "1A2B3C4D5E6F7G8H9I0J1K".into() }
        );
        assert_eq!(
            parse_target("spotify:playlist:37i9dQZF1DXcBWIGoYBM5M").unwrap(),
            Target::Spotify { kind: "playlist".into(), id: "37i9dQZF1DXcBWIGoYBM5M".into() }
        );
        assert_eq!(
            parse_target("37i9dQZF1DXcBWIGoYBM5M").unwrap(),
            Target::Spotify { kind: "playlist".into(), id: "37i9dQZF1DXcBWIGoYBM5M".into() }
        );
        assert_eq!(
            parse_target("https://soundcloud.com/artist/song").unwrap(),
            Target::Url("https://soundcloud.com/artist/song".into())
        );
    }

    #[test]
    fn parse_html_cfg() {
        let html = r#"
const turnstileConfig = {
  requiresVerification: false,
  siteKey: "0x123",
  action: "clearance",
  clearanceEndpoint: '/api/turnstile_clearance.php',
  clearanceExpiresIn: 0};
const playlistRequestSignature = {
  enabled: true,
  endpoint: '/api/get_signature.php',
  tokenEndpoint: '/api/get_request_token.php',
  requestToken: "deadbeef1234",
  wire: {"token_param":"tp","ctx_param":"cp","action_param":"ap","sig_header":"X-SIG","exp_header":"X-EXP","actions":{"get_playlist":"gp","download_track":"dt","download_playlist":"dp"}}};
const user_ip = "203.0.113.5";
"#;
        let cfg = PageCfg::from_html(html).unwrap();
        assert!(!cfg.turnstile_on);
        assert!(cfg.sig_enabled);
        assert_eq!(cfg.req_token, "deadbeef1234");
        assert_eq!(cfg.sig_header, "X-SIG");
        assert_eq!(cfg.actions["download_track"], "dt");
        assert_eq!(cfg.user_ip, "203.0.113.5");
    }

    #[test]
    fn filename_stuff() {
        let cd = r#"attachment; filename="fallback.mp3"; filename*=UTF-8''Rick%20Astley%20-%20Never%20Gonna%20Give%20You%20Up.mp3"#;
        assert_eq!(cd_filename(cd).as_deref(), Some("Rick Astley - Never Gonna Give You Up.mp3"));
        assert_eq!(sanitize_filename("foo/bar:baz?*.mp3."), "foo_bar_baz__.mp3");
    }
}
