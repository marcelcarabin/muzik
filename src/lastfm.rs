//! Last.fm scrobbling. Off until `muzik lastfm-login` saves an account in
//! `~/.muzik/lastfm.json`; nothing is sent anywhere before that.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Value};

const API: &str = "https://ws.audioscrobbler.com/2.0/";

pub struct Account {
    key: String,
    secret: String,
    session: String,
    pub user: String,
}

fn path() -> PathBuf {
    crate::socket_path().with_file_name("lastfm.json")
}

/// The saved account, if there is one.
pub fn account() -> Option<Account> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path()).ok()?).ok()?;
    let field = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(String::from);
    Some(Account { key: field("key")?, secret: field("secret")?, session: field("session")?, user: field("user")? })
}

/// Last.fm's request signature: every parameter but `format`, sorted, then the secret.
fn sign(params: &BTreeMap<&str, String>, secret: &str) -> String {
    let mut text = String::new();
    for (k, v) in params {
        if *k != "format" {
            text.push_str(k);
            text.push_str(v);
        }
    }
    text.push_str(secret);
    format!("{:x}", md5::compute(text))
}

fn call(mut params: BTreeMap<&str, String>, secret: &str) -> Result<Value, String> {
    let sig = sign(&params, secret);
    params.insert("api_sig", sig);
    params.insert("format", "json".into());
    let form: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let reply = match ureq::post(API).set("User-Agent", "muzik/0.1").timeout(Duration::from_secs(10)).send_form(&form) {
        Ok(reply) => reply,
        Err(ureq::Error::Status(_, reply)) => reply,
        Err(e) => return Err(e.to_string()),
    };
    let body = reply.into_string().map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    match v["message"].as_str() {
        Some(message) if v.get("error").is_some() => Err(message.to_string()),
        _ => Ok(v),
    }
}

fn track_params<'a>(account: &Account, method: &str, artist: &str, title: &str, duration: Option<f64>) -> BTreeMap<&'a str, String> {
    let mut p = BTreeMap::new();
    p.insert("method", method.to_string());
    p.insert("api_key", account.key.clone());
    p.insert("sk", account.session.clone());
    p.insert("artist", artist.to_string());
    p.insert("track", title.to_string());
    if let Some(d) = duration {
        p.insert("duration", (d.round() as u64).to_string());
    }
    p
}

pub fn now_playing(account: &Account, artist: &str, title: &str, duration: Option<f64>) -> Result<(), String> {
    call(track_params(account, "track.updateNowPlaying", artist, title, duration), &account.secret).map(|_| ())
}

/// `started`: when the song began, in Unix seconds.
pub fn scrobble(account: &Account, artist: &str, title: &str, duration: Option<f64>, started: u64) -> Result<(), String> {
    let mut p = track_params(account, "track.scrobble", artist, title, duration);
    p.insert("timestamp", started.to_string());
    call(p, &account.secret).map(|_| ())
}

fn ask(prompt: &str) -> String {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    line.trim().to_string()
}

/// `muzik lastfm-login`: authorize muzik with an API account and save the session.
pub fn login() -> Result<(), String> {
    println!("Create an API account at https://www.last.fm/api/account/create (any name works),");
    println!("then paste its key and shared secret here.");
    let key = ask("API key: ");
    let secret = ask("Shared secret: ");
    if key.is_empty() || secret.is_empty() {
        return Err("key and secret are both needed".into());
    }
    let mut p = BTreeMap::new();
    p.insert("method", "auth.getToken".to_string());
    p.insert("api_key", key.clone());
    let token = call(p, &secret)?["token"].as_str().ok_or("no token in reply")?.to_string();
    println!("\nAllow muzik here, then come back:\nhttps://www.last.fm/api/auth/?api_key={key}&token={token}");
    ask("Press Return once allowed… ");
    let mut p = BTreeMap::new();
    p.insert("method", "auth.getSession".to_string());
    p.insert("api_key", key.clone());
    p.insert("token", token);
    let reply = call(p, &secret)?;
    let session = reply["session"]["key"].as_str().ok_or("no session in reply")?;
    let user = reply["session"]["name"].as_str().unwrap_or("");
    let body = json!({"key": key, "secret": secret, "session": session, "user": user}).to_string();
    let path = path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
    println!("Scrobbling as {user}. Restart the player to pick it up: muzik quit");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn signature_skips_format_and_sorts() {
        let mut p = std::collections::BTreeMap::new();
        p.insert("method", "auth.getToken".to_string());
        p.insert("api_key", "k".to_string());
        p.insert("format", "json".to_string());
        assert_eq!(super::sign(&p, "s"), format!("{:x}", md5::compute("api_keykmethodauth.getTokens")));
    }
}
