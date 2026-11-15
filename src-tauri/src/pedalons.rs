//! Agenda Pédalons (https://www.pedalons.fr), par son API (contrat
//! `contracts/openapi.yaml` du dépôt de Pédalons) :
//!
//! - connexion : OAuth 2.0 avec PKCE, par le navigateur. Organisons ne voit jamais
//!   le mot de passe. Pas d'inscription d'application ni de secret : `client_id`
//!   est un nom (« Organisons »), affiché sur la page de consentement et dans
//!   Profil → Appareils et services. Organisons écoute un instant sur
//!   `http://127.0.0.1:<port libre>/pedalons` (adresse de retour, que Pédalons ne
//!   vérifie pas), reçoit le code, l'échange (`POST /api/oauth/token`) contre un
//!   jeton d'accès (15 min) et un jeton de renouvellement (90 jours sans usage),
//!   qui tourne à chaque renouvellement. Seul ce dernier est gardé, dans le
//!   gestionnaire d'identifiants ; le jeton d'accès reste en mémoire ;
//! - compte : `GET /api/users/me` (nom affiché, e-mail) ;
//! - agenda : `GET /api/calendar/events` (sorties et étapes de voyage des équipes) ;
//! - parcours : la sortie (`/api/teams/{équipe}/rides/{sortie}`, un parcours par
//!   groupe) ou le voyage (`/api/teams/{équipe}/trips/{voyage}`, un par étape),
//!   puis le GPX : `GET /api/device/routes/{équipe}/{parcours}/gpx`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::http::agent;

const BASE: &str = "https://www.pedalons.fr";
const SERVICE: &str = "Organisons Pédalons";
/// Nom de l'application chez Pédalons (page de consentement, Profil → Appareils et services).
const CLIENT_ID: &str = "Organisons";
/// Délai laissé pour autoriser l'accès dans le navigateur.
const WAIT: Duration = Duration::from_secs(5 * 60);
const RECONNECT: &str = "Pédalons se connecte maintenant par ton navigateur : reconnecte-toi dans Connexions → Pédalons.";

/// Numéro de la tentative de connexion en cours : une nouvelle tentative, ou Annuler,
/// arrête la précédente (qui attend encore le retour du navigateur).
static ATTEMPT: AtomicU64 = AtomicU64::new(0);

/// Compte enregistré. `client_id` n'existait pas avec l'ancienne connexion par mot de
/// passe : un compte enregistré à l'ancienne ne se lit plus, il faut se reconnecter.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Account {
    client_id: String,
    email: String,
    display_name: String,
    refresh_token: String,
}

/// Ce que l'interface voit du compte (jamais les jetons).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountInfo {
    pub email: String,
    pub display_name: String,
}

/// État de la connexion : le compte, ou un message (ancien compte à reconnecter).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub account: Option<AccountInfo>,
    pub notice: Option<String>,
}

/// Une sortie ou une étape de voyage de l'agenda.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    pub id: String,
    pub title: String,
    pub start: String,
    /// « RIDE » ou « TRIP_STAGE ».
    pub kind: String,
    pub team_slug: String,
    pub team_name: String,
    pub entity_slug: String,
    pub trip_slug: Option<String>,
    pub start_place: Option<String>,
    pub distance_km: Option<f64>,
    pub elevation_gain: Option<f64>,
    /// Inscrit à cette sortie.
    pub registered: bool,
    pub group_name: Option<String>,
    pub finished: bool,
    /// Déjà importé dans Organisons.
    #[serde(default)]
    pub imported: bool,
}

fn entry() -> Result<keyring::Entry, String> {
    keyring::Entry::new(SERVICE, "compte").map_err(|e| format!("Gestionnaire d'identifiants : {e}"))
}

/// Ce que contient le gestionnaire d'identifiants.
enum Stored {
    None,
    /// Compte de l'ancienne connexion par mot de passe (inutilisable).
    Legacy,
    Account(Account),
}

fn stored() -> Stored {
    let Some(json) = entry().ok().and_then(|e| e.get_password().ok()) else { return Stored::None };
    match serde_json::from_str::<Account>(&json) {
        Ok(a) => Stored::Account(a),
        Err(_) => Stored::Legacy,
    }
}

/// Compte utilisable, ou l'explication pour se (re)connecter.
fn load() -> Result<Account, String> {
    match stored() {
        Stored::Account(a) => Ok(a),
        Stored::Legacy => Err(RECONNECT.into()),
        Stored::None => Err("Pas connecté à Pédalons : connecte-toi dans Connexions → Pédalons.".into()),
    }
}

fn save(a: &Account) -> Result<(), String> {
    entry()?.set_password(&serde_json::to_string(a).map_err(|e| e.to_string())?).map_err(|e| format!("Gestionnaire d'identifiants : {e}"))
}

fn forget() -> Result<(), String> {
    if let Ok(mut c) = access_cache().lock() {
        *c = None;
    }
    match entry()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(format!("Gestionnaire d'identifiants : {e}")),
    }
}

/// Jeton d'accès en mémoire seulement, avec son heure d'expiration.
fn access_cache() -> &'static Mutex<Option<(String, Instant)>> {
    static C: Mutex<Option<(String, Instant)>> = Mutex::new(None);
    &C
}

/// Un seul renouvellement à la fois : le jeton de renouvellement tourne à chaque usage.
fn refresh_lock() -> &'static Mutex<()> {
    static L: Mutex<()> = Mutex::new(());
    &L
}

fn http_error(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(401, _) => "Pédalons a refusé l'accès : reconnecte-toi dans Connexions → Pédalons.".into(),
        ureq::Error::Status(400, r) => crate::http::status("Pédalons (demande refusée)", 400, r),
        ureq::Error::Status(403, _) => "Pédalons a refusé l'accès (session expirée ou sortie privée) : reconnecte-toi si besoin.".into(),
        ureq::Error::Status(404, _) => "Pédalons ne trouve pas cette sortie ou ce parcours (supprimé ?).".into(),
        ureq::Error::Status(429, r) => {
            let wait = r.header("Retry-After").map(|s| format!(" (dans {s} s)")).unwrap_or_default();
            format!("Pédalons limite les essais : réessaie plus tard{wait}.")
        }
        ureq::Error::Status(code, r) => crate::http::status("Pédalons", code, r),
        ureq::Error::Transport(t) => crate::http::unreachable("Pédalons", t),
    }
}

fn read_json(resp: ureq::Response) -> Result<serde_json::Value, String> {
    let mut body = String::new();
    resp.into_reader().take(20 * 1024 * 1024).read_to_string(&mut body).map_err(|e| format!("Réponse de Pédalons illisible : {e}"))?;
    serde_json::from_str(&body).map_err(|e| format!("Réponse de Pédalons inattendue : {e}"))
}

fn remember_access(token: &str, expires_in: Option<u64>) {
    // Marge d'une minute avant l'expiration annoncée (15 minutes).
    let secs = expires_in.unwrap_or(900).saturating_sub(60).max(30);
    if let Ok(mut c) = access_cache().lock() {
        *c = Some((token.to_string(), Instant::now() + Duration::from_secs(secs)));
    }
}

// ---- OAuth -----------------------------------------------------------------

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Chaîne au hasard (octets sûrs du système), en Base64URL.
fn random(n: usize) -> Result<String, String> {
    let mut buf = vec![0u8; n];
    getrandom::getrandom(&mut buf).map_err(|e| format!("Générateur aléatoire du système : {e}"))?;
    Ok(b64url(&buf))
}

/// `code_challenge` PKCE (S256) : Base64URL sans remplissage du SHA-256 du verifier.
fn challenge(verifier: &str) -> String {
    b64url(&Sha256::digest(verifier.as_bytes()))
}

fn dec(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() && s.is_char_boundary(i + 3) => match u8::from_str_radix(&s[i + 1..i + 3], 16) {
                Ok(v) => {
                    out.push(v);
                    i += 2;
                }
                Err(_) => out.push(b'%'),
            },
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Valeur d'un paramètre de la chaîne de requête.
fn param(query: &str, key: &str) -> Option<String> {
    query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == key).map(|(_, v)| dec(v))
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Réponse d'un `POST /api/oauth/token` réussi.
struct Tokens {
    access: String,
    expires_in: Option<u64>,
    refresh: Option<String>,
}

/// Erreur du point d'accès des jetons : `invalid_grant` veut dire « reconnecte-toi ».
enum TokenError {
    InvalidGrant,
    Other(String),
}

fn token_request(form: &[(&str, &str)]) -> Result<Tokens, TokenError> {
    let body = form.iter().map(|(k, v)| format!("{k}={}", seg(v))).collect::<Vec<_>>().join("&");
    let resp = agent()
        .post(&format!("{BASE}/api/oauth/token"))
        .set("Content-Type", "application/x-www-form-urlencoded")
        .set("Accept", "application/json")
        .send_string(&body);
    let resp = match resp {
        Ok(r) => r,
        Err(ureq::Error::Status(400, r)) => {
            let v: serde_json::Value = serde_json::from_str(&r.into_string().unwrap_or_default()).unwrap_or_default();
            let code = v["error"].as_str().unwrap_or("demande refusée");
            if code == "invalid_grant" {
                return Err(TokenError::InvalidGrant);
            }
            let detail = v["error_description"].as_str().map(|d| format!(" : {d}")).unwrap_or_default();
            return Err(TokenError::Other(format!("Pédalons a refusé la demande de jeton ({code}{detail}).")));
        }
        Err(e) => return Err(TokenError::Other(http_error(e))),
    };
    let v = read_json(resp).map_err(TokenError::Other)?;
    let access = v["access_token"].as_str().ok_or_else(|| TokenError::Other("Réponse de Pédalons sans jeton d'accès.".into()))?;
    Ok(Tokens {
        access: access.to_string(),
        expires_in: v["expires_in"].as_u64(),
        refresh: v["refresh_token"].as_str().filter(|s| !s.is_empty()).map(str::to_string),
    })
}

pub fn status() -> Status {
    match stored() {
        Stored::Account(a) => Status { account: Some(AccountInfo { email: a.email, display_name: a.display_name }), notice: None },
        Stored::Legacy => Status { account: None, notice: Some(RECONNECT.into()) },
        Stored::None => Status { account: None, notice: None },
    }
}

/// Abandonne la connexion en cours (le serveur local s'arrête).
pub fn cancel() {
    ATTEMPT.fetch_add(1, Ordering::SeqCst);
}

fn reply(stream: &mut TcpStream, status: &str, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// Connexion par le navigateur : ouvre la page d'autorisation de Pédalons (par `open`),
/// attend le retour sur le serveur local (5 minutes au plus), échange le code et
/// enregistre le jeton de renouvellement.
pub fn connect(open: impl FnOnce(&str) -> Result<(), String>) -> Result<AccountInfo, String> {
    let attempt = ATTEMPT.fetch_add(1, Ordering::SeqCst) + 1;
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| format!("Serveur local impossible pour le retour de Pédalons : {e}"))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let redirect = format!("http://127.0.0.1:{port}/pedalons");
    let verifier = random(32)?;
    let state = random(16)?;
    let url = format!(
        "{BASE}/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&code_challenge={}&code_challenge_method=S256&state={}",
        seg(CLIENT_ID),
        seg(&redirect),
        challenge(&verifier),
        seg(&state)
    );
    open(&url)?;

    let deadline = Instant::now() + WAIT;
    loop {
        if ATTEMPT.load(Ordering::SeqCst) != attempt {
            return Err("Connexion à Pédalons annulée.".into());
        }
        if Instant::now() > deadline {
            return Err("Pas de réponse de Pédalons après 5 minutes : connexion abandonnée. Recommence quand tu veux.".into());
        }
        let mut stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(150));
                continue;
            }
            Err(e) => return Err(format!("Serveur local du retour de Pédalons : {e}")),
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = [0u8; 8192];
        let n = stream.read(&mut buf).unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]).to_string();
        let target = req.split_whitespace().nth(1).unwrap_or("/").to_string();
        let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
        // Autre requête (icône du site…) ou state inconnu : on attend le bon retour.
        if path != "/pedalons" || param(query, "state").as_deref() != Some(state.as_str()) {
            reply(&mut stream, "404 Not Found", "");
            continue;
        }
        let result = match (param(query, "code"), param(query, "error")) {
            (Some(code), _) => finish(&code, &redirect, &verifier),
            (None, Some(e)) if e == "access_denied" => Err("tu as refusé l'accès, Organisons n'est pas connecté.".into()),
            (None, Some(e)) => Err(format!("Pédalons a refusé l'autorisation ({e}).")),
            (None, None) => Err("retour de Pédalons sans code d'autorisation, recommence la connexion.".into()),
        };
        let message = match &result {
            Ok(_) => "Organisons est connecté à Pédalons, tu peux fermer cet onglet.".to_string(),
            Err(e) => format!("La connexion à Pédalons n'a pas abouti : {e} Tu peux fermer cet onglet."),
        };
        let page = format!(
            "<!doctype html><html lang=fr><meta charset=utf-8><title>Organisons</title><body style=\"font-family:sans-serif;padding:3em;max-width:40em\"><h2>Organisons</h2><p>{}</p></body></html>",
            html_escape(&message)
        );
        reply(&mut stream, "200 OK", &page);
        return result.map_err(|e| format!("Connexion à Pédalons : {e}"));
    }
}

/// Échange du code, puis lecture du compte et enregistrement.
fn finish(code: &str, redirect: &str, verifier: &str) -> Result<AccountInfo, String> {
    let t = token_request(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("client_id", CLIENT_ID),
        ("redirect_uri", redirect),
        ("code_verifier", verifier),
    ])
    .map_err(|e| match e {
        TokenError::InvalidGrant => "Pédalons a refusé le code d'autorisation (expiré ou déjà utilisé), recommence la connexion.".to_string(),
        TokenError::Other(m) => m,
    })?;
    let refresh = t.refresh.ok_or("Pédalons n'a pas renvoyé de jeton de renouvellement.")?;
    let me = agent().get(&format!("{BASE}/api/users/me")).set("Authorization", &format!("Bearer {}", t.access)).call().map_err(http_error)?;
    let me = read_json(me)?;
    let email = opt_str(&me["email"]).unwrap_or_default();
    let display_name = opt_str(&me["displayName"]).unwrap_or_else(|| email.clone());
    let a = Account { client_id: CLIENT_ID.into(), email, display_name, refresh_token: refresh };
    save(&a)?;
    remember_access(&t.access, t.expires_in);
    Ok(AccountInfo { email: a.email, display_name: a.display_name })
}

/// Oublie le jeton local. L'accès peut aussi être retiré dans Pédalons (Profil → Appareils et services).
pub fn logout() -> Result<(), String> {
    cancel();
    forget()
}

fn cached() -> Option<String> {
    let (t, until) = access_cache().lock().ok()?.clone()?;
    (Instant::now() < until).then_some(t)
}

/// Jeton d'accès valide : celui en mémoire, sinon un nouveau par le jeton de renouvellement.
/// `stale` : jeton refusé par Pédalons (401), à remplacer même s'il n'a pas expiré.
fn access(stale: Option<&str>) -> Result<String, String> {
    if stale.is_none() {
        if let Some(t) = cached() {
            return Ok(t);
        }
    }
    let _guard = refresh_lock().lock().unwrap_or_else(|e| e.into_inner());
    // Un autre appel vient peut-être de renouveler pendant qu'on attendait.
    if let Some(t) = cached() {
        if Some(t.as_str()) != stale {
            return Ok(t);
        }
    }
    let mut a = load()?;
    let t = match token_request(&[("grant_type", "refresh_token"), ("refresh_token", &a.refresh_token), ("client_id", CLIENT_ID)]) {
        Ok(t) => t,
        Err(TokenError::InvalidGrant) => {
            // Jeton expiré (90 jours sans usage) ou accès retiré dans Pédalons.
            let _ = forget();
            return Err("Session Pédalons expirée ou accès retiré : reconnecte-toi dans Connexions → Pédalons.".into());
        }
        Err(TokenError::Other(m)) => return Err(m),
    };
    // Jeton de renouvellement tourné : le nouveau remplace l'ancien (absent pendant le délai de grâce).
    if let Some(next) = t.refresh {
        a.refresh_token = next;
        save(&a)?;
    }
    remember_access(&t.access, t.expires_in);
    Ok(t.access)
}

/// GET authentifié ; un refus 401 redemande un jeton d'accès une fois.
fn get(path: &str) -> Result<ureq::Response, String> {
    let url = format!("{BASE}{path}");
    let token = access(None)?;
    match agent().get(&url).set("Authorization", &format!("Bearer {token}")).call() {
        Err(ureq::Error::Status(401, _)) => {
            agent().get(&url).set("Authorization", &format!("Bearer {}", access(Some(&token))?)).call().map_err(http_error)
        }
        r => r.map_err(http_error),
    }
}

fn seg(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn opt_str(v: &serde_json::Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

/// Instant ISO 8601 complet attendu par Pédalons (`Instant.parse`) : une date seule
/// (AAAA-MM-JJ) devient minuit UTC, sinon c'est un refus 400.
fn instant(d: &str) -> String {
    let d = d.trim();
    if d.len() == 10 { format!("{d}T00:00:00Z") } else { d.to_string() }
}

/// Sorties et étapes des équipes entre deux dates (AAAA-MM-JJ), les plus proches d'abord.
pub fn events(from: &str, to: &str) -> Result<Vec<Event>, String> {
    let v = read_json(get(&format!("/api/calendar/events?from={}&to={}", seg(&instant(from)), seg(&instant(to))))?)?;
    let mut out: Vec<Event> = v["events"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|e| {
            Some(Event {
                id: opt_str(&e["id"])?,
                title: opt_str(&e["title"]).unwrap_or_else(|| "Sans titre".into()),
                start: opt_str(&e["start"]).unwrap_or_default(),
                kind: opt_str(&e["type"]).unwrap_or_else(|| "RIDE".into()),
                team_slug: opt_str(&e["teamSlug"])?,
                team_name: opt_str(&e["teamName"]).unwrap_or_default(),
                entity_slug: opt_str(&e["entitySlug"])?,
                trip_slug: opt_str(&e["tripSlug"]),
                start_place: opt_str(&e["startPlaceName"]),
                distance_km: e["distance"].as_f64().map(|m| m / 1000.0),
                elevation_gain: e["elevationGain"].as_f64(),
                registered: e["registered"].as_bool().unwrap_or(false),
                group_name: opt_str(&e["groupName"]),
                finished: e["finished"].as_bool().unwrap_or(false),
                imported: false,
            })
        })
        .collect();
    out.sort_by(|a, b| a.start.cmp(&b.start));
    Ok(out)
}

/// Parcours d'un événement : (identifiant, nom). Une sortie a un parcours par groupe
/// (celui de son groupe si on y est inscrit) ; une étape de voyage a le sien.
pub fn routes(e: &Event) -> Result<Vec<(String, String)>, String> {
    let team = seg(&e.team_slug);
    let mut out: Vec<(String, String)> = Vec::new();
    let mut push = |slug: Option<String>, label: String| {
        if let Some(s) = slug {
            if !out.iter().any(|(x, _)| *x == s) {
                out.push((s, label));
            }
        }
    };
    if e.kind == "TRIP_STAGE" {
        let trip = e.trip_slug.as_deref().ok_or("Étape sans voyage.")?;
        let v = read_json(get(&format!("/api/teams/{team}/trips/{}", seg(trip)))?)?;
        for s in v["stages"].as_array().cloned().unwrap_or_default() {
            if s["slug"].as_str() == Some(e.entity_slug.as_str()) {
                push(opt_str(&s["route"]["slug"]).or_else(|| opt_str(&s["routeSlug"])), e.title.clone());
            }
        }
    } else {
        let v = read_json(get(&format!("/api/teams/{team}/rides/{}", seg(&e.entity_slug)))?)?;
        let groups = v["groups"].as_array().cloned().unwrap_or_default();
        let mine: Vec<&serde_json::Value> = groups.iter().filter(|g| g["registered"].as_bool() == Some(true)).collect();
        let chosen = if mine.is_empty() { groups.iter().collect::<Vec<_>>() } else { mine };
        for g in chosen {
            let label = match g["name"].as_str() {
                Some(n) if groups.len() > 1 => format!("{} – {n}", e.title),
                _ => e.title.clone(),
            };
            push(opt_str(&g["routeSlug"]), label);
        }
        push(opt_str(&v["routeSlug"]), e.title.clone());
    }
    if out.is_empty() {
        return Err(format!("« {} » n'a pas encore de parcours sur Pédalons.", e.title));
    }
    Ok(out)
}

/// Télécharge le GPX d'un parcours.
pub fn download(team_slug: &str, route_slug: &str, dest: &Path) -> Result<(), String> {
    let resp = get(&format!("/api/device/routes/{}/{}/gpx", seg(team_slug), seg(route_slug)))?;
    let mut bytes = Vec::new();
    resp.into_reader().take(100 * 1024 * 1024).read_to_end(&mut bytes).map_err(|e| format!("Téléchargement interrompu : {e}"))?;
    if !bytes.windows(4).any(|w| w == b"<gpx") {
        return Err("Pédalons n'a pas renvoyé de GPX.".into());
    }
    std::fs::write(dest, &bytes).map_err(|e| format!("{} : {e}", dest.display()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn segments_d_url() {
        assert_eq!(super::seg("sortie du 12/11"), "sortie%20du%2012%2F11");
        assert_eq!(super::seg("2026-11-11T00:00:00Z"), "2026-11-11T00%3A00%3A00Z");
        assert_eq!(super::instant("2026-11-11"), "2026-11-11T00:00:00Z");
        assert_eq!(super::instant("2026-11-11T08:00:00Z"), "2026-11-11T08:00:00Z");
    }

    #[test]
    fn pkce_et_retour() {
        // Exemple de la RFC 7636, annexe B.
        assert_eq!(super::challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        let v = super::random(32).unwrap();
        assert_eq!(v.len(), 43);
        assert_ne!(v, super::random(32).unwrap());
        assert_eq!(super::param("code=a%2Bb&state=x_y", "code").as_deref(), Some("a+b"));
        assert_eq!(super::param("error=access_denied&state=s", "error").as_deref(), Some("access_denied"));
        assert_eq!(super::param("state=s", "code"), None);
        assert_eq!(super::html_escape("<a & b>"), "&lt;a &amp; b&gt;");
    }

    #[test]
    fn ancien_compte_illisible() {
        // Compte de l'ancienne connexion par mot de passe : plus lu, il faut se reconnecter.
        let old = r#"{"email":"x","display_name":"y","refresh_token":"z"}"#;
        assert!(serde_json::from_str::<super::Account>(old).is_err());
    }
}
