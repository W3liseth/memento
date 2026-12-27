//! Mise à jour depuis l'application : Memento lit les versions publiées sur GitHub, télécharge
//! le programme, le vérifie, prend sa place et se relance. Aucun installeur ne s'ouvre.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

#[cfg(target_os = "linux")]
use self::linux as os;
#[cfg(target_os = "macos")]
use self::macos as os;
#[cfg(windows)]
use self::windows as os;

/// Version de ce programme, celle de `Cargo.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Demande au programme d'écrire sa version, puis de s'arrêter.
pub const VERSION_ARGUMENT: &str = "--version";
/// Reçu au redémarrage : l'ancien programme finit de se fermer.
pub const RESTART_ARGUMENT: &str = "--apres-maj";

const CHANGELOG: &str = include_str!("../../CHANGELOG.md");
/// Attente entre deux recherches automatiques.
const PERIOD: Duration = Duration::from_secs(6 * 3600);
/// Bien au-delà de la taille du programme : arrête un téléchargement qui n'en finirait pas.
const MAX_PACKAGE: u64 = 300_000_000;

type Version = [u32; 3];

/// « v1.2.3 » ou « 1.2.3 ». Une version d'essai (« 1.2.3-beta ») n'est jamais proposée.
fn parse(version: &str) -> Option<Version> {
    let mut parts = version.trim().trim_start_matches('v').split('.');
    let mut next = || parts.next()?.parse().ok();
    let version = [next()?, next()?, next()?];
    parts.next().is_none().then_some(version)
}

/// Ce qu'apporte une version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub version: String,
    /// Titres « ### », listes « - » et gras, comme dans `CHANGELOG.md`.
    pub text: String,
}

/// Ce programme est-il plus récent que la version `seen` ?
pub fn is_newer_than(seen: &str) -> bool {
    parse(seen).is_some_and(|seen| parse(VERSION).is_some_and(|current| current > seen))
}

/// Notes de toutes les versions jusqu'à celle-ci, la plus récente en premier.
pub fn history() -> Vec<Note> {
    changelog(CHANGELOG)
}

fn changelog(text: &str) -> Vec<Note> {
    let sections = text.split("\n## ").skip(1);
    sections
        .filter_map(|section| {
            let (title, text) = section.split_once('\n')?;
            let version = title.split_whitespace().next()?.to_owned();
            parse(&version)?;
            let text = text.trim().to_owned();
            Some(Note { version, text })
        })
        .collect()
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    size: u64,
    /// « sha256:… », calculé par GitHub à la publication.
    #[serde(default)]
    digest: Option<String>,
}

/// Version plus récente, prête à être installée.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub version: String,
    /// De la plus récente à la plus ancienne, sans celles déjà installées.
    pub notes: Vec<Note>,
    pub size: u64,
    url: String,
    sha256: String,
}

/// Plus récente version publiée pour ce système après `current`.
fn pick(releases: &[Release], current: Version) -> Option<Offer> {
    let mut newer: Vec<_> = releases
        .iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter_map(|r| Some((parse(&r.tag_name)?, r)))
        .filter(|(version, _)| *version > current)
        .collect();
    newer.sort_by_key(|(version, _)| std::cmp::Reverse(*version));
    let name = |version: &Version| version.map(|n| n.to_string()).join(".");
    let (at, asset, sha256) = newer.iter().enumerate().find_map(|(at, (_, release))| {
        let asset = release.assets.iter().find(|a| a.name == os::PACKAGE)?;
        let sha256 = asset.digest.as_ref()?.strip_prefix("sha256:")?;
        Some((at, asset, sha256))
    })?;
    let notes = newer[at..].iter().map(|(version, release)| {
        // Après ce repère, la page de GitHub explique quel fichier télécharger.
        let body = release.body.as_deref().unwrap_or_default();
        let text = body.split("<!--").next().unwrap_or_default();
        Note {
            version: name(version),
            text: text.trim().replace("\r\n", "\n"),
        }
    });
    Some(Offer {
        version: name(&newer[at].0),
        notes: notes.collect(),
        size: asset.size,
        url: asset.browser_download_url.clone(),
        sha256: sha256.to_lowercase(),
    })
}

/// Adresse de la liste des versions. `MEMENTO_UPDATE_URL` la remplace pour les essais.
fn releases_url() -> Result<String> {
    if let Ok(url) = std::env::var("MEMENTO_UPDATE_URL") {
        return Ok(url);
    }
    let repository = env!("CARGO_PKG_REPOSITORY")
        .strip_prefix("https://github.com/")
        .context("dépôt de Memento inconnu")?;
    Ok(format!(
        "https://api.github.com/repos/{repository}/releases?per_page=30"
    ))
}

fn agent(url: &str) -> ureq::Agent {
    let tls = if cfg!(target_os = "linux") {
        TlsConfig::builder().provider(TlsProvider::Rustls)
    } else {
        TlsConfig::builder()
            .provider(TlsProvider::NativeTls)
            .root_certs(RootCerts::PlatformVerifier)
    };
    let stall = Some(Duration::from_secs(30));
    ureq::Agent::config_builder()
        .tls_config(tls.build())
        // Une adresse d'essai locale est la seule à pouvoir se passer de chiffrement.
        .https_only(url.starts_with("https://"))
        .user_agent(format!("memento/{VERSION}"))
        .timeout_connect(stall)
        .timeout_recv_response(stall)
        .timeout_per_read(stall)
        .build()
        .into()
}

fn fetch(url: &str) -> Result<Vec<Release>> {
    let mut response = agent(url)
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .call()
        .context("GitHub ne répond pas")?;
    let text = response.body_mut().read_to_string()?;
    serde_json::from_str(&text).context("réponse de GitHub illisible")
}

fn download(offer: &Offer, mut progress: impl FnMut(u64)) -> Result<Vec<u8>> {
    ensure!(offer.size <= MAX_PACKAGE, "téléchargement trop volumineux");
    let mut response = agent(&offer.url)
        .get(&offer.url)
        .call()
        .context("téléchargement refusé")?;
    let mut reader = response
        .body_mut()
        .with_config()
        .limit(MAX_PACKAGE)
        .reader();
    let mut package = Vec::with_capacity(offer.size as usize);
    let mut chunk = vec![0; 64 * 1024];
    loop {
        let read = reader
            .read(&mut chunk)
            .context("téléchargement interrompu")?;
        if read == 0 {
            break;
        }
        package.extend_from_slice(&chunk[..read]);
        progress(package.len() as u64);
    }
    let sha256: String = Sha256::digest(&package)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    ensure!(
        sha256 == offer.sha256,
        "le fichier reçu est abîmé, rien n'a été installé"
    );
    Ok(package)
}

/// Met `package` à la place de `target`, après avoir vérifié que le nouveau programme démarre.
fn replace(package: &[u8], target: &Path, version: &str) -> Result<()> {
    let fresh = os::unpack(package, target).with_context(|| {
        let folder = target.parent().unwrap_or(target);
        format!("écriture dans {}", folder.display())
    })?;
    let done = check(&os::program(&fresh), version).and_then(|()| os::swap(&fresh, target));
    if done.is_err() {
        os::discard(&fresh);
    }
    done
}

fn check(program: &Path, version: &str) -> Result<()> {
    let output = Command::new(program)
        .arg(VERSION_ARGUMENT)
        .stdin(Stdio::null())
        .output()
        .context("la nouvelle version ne démarre pas sur ce système")?;
    let answer = String::from_utf8_lossy(&output.stdout);
    ensure!(
        output.status.success() && answer.trim() == version,
        "la nouvelle version ne démarre pas sur ce système"
    );
    Ok(())
}

/// Programme compressé seul, écrit à côté de celui qu'il remplace.
#[cfg(not(target_os = "macos"))]
fn unpack_program(package: &[u8], fresh: &Path) -> Result<()> {
    let mut file = std::fs::File::create(fresh)?;
    std::io::copy(&mut flate2::read::GzDecoder::new(package), &mut file)?;
    file.sync_all()?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
pub enum Stage {
    Idle,
    Checking,
    UpToDate,
    Offered,
    /// Part déjà reçue, de 0 à 1.
    Downloading(f32),
    Installing,
    /// En place : elle sert dès le prochain lancement.
    Installed,
    Failed(String),
}

#[derive(Clone)]
pub struct Status {
    pub stage: Stage,
    pub offer: Option<Arc<Offer>>,
}

impl Status {
    pub fn is_busy(&self) -> bool {
        matches!(
            self.stage,
            Stage::Checking | Stage::Downloading(_) | Stage::Installing
        )
    }
}

pub struct Updater {
    status: Arc<Mutex<Status>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    last_check: Option<Instant>,
}

impl Updater {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        // Le programme remplacé n'a pas toujours fini de se fermer.
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(4));
            if let Ok(target) = os::target() {
                os::clean(&target);
            }
        });
        Self {
            status: Arc::new(Mutex::new(Status {
                stage: Stage::Idle,
                offer: None,
            })),
            wake: Arc::new(wake),
            last_check: None,
        }
    }

    pub fn status(&self) -> Status {
        self.status.lock().clone()
    }

    /// Cherche si la dernière recherche date.
    pub fn check_regularly(&mut self) {
        if self.last_check.is_none_or(|at| at.elapsed() >= PERIOD) {
            self.check();
        }
    }

    pub fn check(&mut self) {
        self.last_check = Some(Instant::now());
        self.work(Stage::Checking, |status| {
            let current = parse(VERSION).context("version de Memento illisible")?;
            let offer = pick(&fetch(&releases_url()?)?, current).map(Arc::new);
            let mut status = status.lock();
            status.stage = match offer {
                Some(_) => Stage::Offered,
                None => Stage::UpToDate,
            };
            status.offer = offer;
            Ok(())
        });
    }

    pub fn install(&self) {
        let Some(offer) = self.status().offer else {
            return;
        };
        let wake = Arc::clone(&self.wake);
        self.work(Stage::Downloading(0.0), move |status| {
            let target = os::target()?;
            let size = offer.size.max(1) as f32;
            let mut shown = 0;
            let package = download(&offer, |received| {
                let percent = (received as f32 / size * 100.0) as u32;
                if percent > shown {
                    shown = percent;
                    status.lock().stage = Stage::Downloading((percent as f32 / 100.0).min(1.0));
                    wake();
                }
            })?;
            status.lock().stage = Stage::Installing;
            wake();
            replace(&package, &target, &offer.version)?;
            os::register(&target, &offer.version);
            status.lock().stage = Stage::Installed;
            Ok(())
        });
    }

    fn work(&self, first: Stage, job: impl FnOnce(&Mutex<Status>) -> Result<()> + Send + 'static) {
        {
            let mut status = self.status.lock();
            if status.is_busy() || status.stage == Stage::Installed {
                return;
            }
            status.stage = first;
        }
        let (status, wake) = (Arc::clone(&self.status), Arc::clone(&self.wake));
        std::thread::spawn(move || {
            if let Err(e) = job(&status) {
                status.lock().stage = Stage::Failed(format!("{e:#}"));
            }
            wake();
        });
    }
}

/// Programme à relancer après une mise à jour. À demander avant de la faire : Linux ne sait plus
/// ensuite où se trouvait celui qui tourne.
pub fn successor() -> Option<PathBuf> {
    os::target().ok().map(|target| os::program(&target))
}

pub fn restart(program: &Path) -> Result<()> {
    Command::new(program)
        .arg(RESTART_ARGUMENT)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("redémarrage de Memento")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::TcpListener;

    use super::*;

    fn release(tag: &str, body: &str, package: &str) -> Release {
        Release {
            tag_name: tag.into(),
            draft: false,
            prerelease: false,
            body: Some(body.into()),
            assets: vec![Asset {
                name: package.into(),
                browser_download_url: format!("https://exemple/{tag}"),
                size: 10,
                digest: Some("sha256:AB".into()),
            }],
        }
    }

    #[test]
    fn versions_are_compared_as_numbers() {
        assert!(parse("v0.10.0") > parse("0.9.12"));
        assert_eq!(parse("1.2"), None);
        assert_eq!(parse("1.2.3-beta"), None);
    }

    #[test]
    fn the_latest_version_comes_with_every_missed_note() {
        let mut draft = release("v9.0.0", "", os::PACKAGE);
        draft.draft = true;
        let releases = [
            release("v0.2.0", "- deux", os::PACKAGE),
            draft,
            release(
                "v0.10.0",
                "- dix\r\n- bis\n\n<!-- fichiers -->\naide",
                os::PACKAGE,
            ),
            release("v0.1.0", "- un", os::PACKAGE),
            release("v0.11.0", "- autre système", "autre.gz"),
        ];
        let offer = pick(&releases, [0, 1, 0]).expect("version");
        assert_eq!(offer.version, "0.10.0");
        assert_eq!(offer.sha256, "ab");
        let notes: Vec<_> = offer.notes.iter().map(|n| n.text.as_str()).collect();
        assert_eq!(notes, ["- dix\n- bis", "- deux"]);
        assert_eq!(pick(&releases, [0, 10, 0]), None);
    }

    /// La publication reprend ce texte : sans lui, elle échouerait.
    #[test]
    fn this_version_has_its_release_notes() {
        let notes = history();
        assert_eq!(notes[0].version, VERSION, "décrire la {VERSION} en premier");
        assert!(notes.iter().all(|n| !n.text.is_empty()));
        assert!(notes.is_sorted_by(|a, b| parse(&a.version) > parse(&b.version)));
        assert_eq!(notes.last().map(|n| n.version.as_str()), Some("0.1.0"));
        assert!(is_newer_than("0.1.0") && !is_newer_than(VERSION));
    }

    /// Sert une version unique, comme GitHub.
    fn serve(package: Vec<u8>, sha256: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("port");
        let address = format!("http://{}", listener.local_addr().expect("adresse"));
        let list = serde_json::json!([{
            "tag_name": format!("v{VERSION}"),
            "body": "- essai",
            "assets": [{
                "name": os::PACKAGE,
                "browser_download_url": format!("{address}/fichier"),
                "size": package.len(),
                "digest": format!("sha256:{sha256}"),
            }],
        }]);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("connexion");
                let mut request = [0; 4096];
                let read = stream.read(&mut request).expect("requête");
                let body = if request[..read].starts_with(b"GET /fichier") {
                    package.clone()
                } else {
                    list.to_string().into_bytes()
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).expect("réponse");
                stream.write_all(&body).expect("réponse");
            }
        });
        address
    }

    fn offer_at(address: &str) -> Offer {
        let releases = fetch(address).expect("liste");
        pick(&releases, [0, 0, 0]).expect("version")
    }

    #[test]
    fn a_damaged_download_is_refused() {
        // Empreinte de « bonjour ».
        let sha256 = "2cb4b1431b84ec15d35ed83bb927e27e8967d75f4bcd9cc4b25c8d879ae23e18";
        let good = offer_at(&serve(b"bonjour".to_vec(), sha256));
        let mut received = 0;
        let package = download(&good, |n| received = n).expect("fichier");
        assert_eq!((package.as_slice(), received), (&b"bonjour"[..], 7));
        let bad = offer_at(&serve(b"bonsoir".to_vec(), sha256));
        assert!(download(&bad, |_| {}).is_err());
    }

    #[test]
    fn a_program_that_does_not_start_changes_nothing() {
        let dir = std::env::temp_dir().join(format!("memento-maj-{}", std::process::id()));
        let target = dir.join(if cfg!(target_os = "macos") {
            "Memento.app"
        } else {
            "memento.exe"
        });
        let program = os::program(&target);
        std::fs::create_dir_all(program.parent().expect("dossier")).expect("dossier");
        std::fs::write(&program, "ancien").expect("programme");
        let result = replace(b"pas une archive", &target, VERSION);
        let kept = std::fs::read_to_string(&program);
        let files = std::fs::read_dir(&dir).expect("dossier").count();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(result.is_err());
        assert_eq!(kept.expect("programme"), "ancien");
        assert_eq!(files, 1, "un reste traîne");
    }

    #[test]
    #[ignore = "a besoin du fichier de mise à jour à publier (MEMENTO_TEST_PACKAGE)"]
    fn the_published_package_replaces_an_older_program() {
        let path = std::env::var_os("MEMENTO_TEST_PACKAGE").expect("MEMENTO_TEST_PACKAGE");
        let package = std::fs::read(path).expect("fichier");
        let sha256: String = Sha256::digest(&package)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let dir = std::env::temp_dir().join(format!("memento-essai-{}", std::process::id()));
        let target = dir.join(if cfg!(target_os = "macos") {
            "Memento.app"
        } else {
            "memento.exe"
        });
        let program = os::program(&target);
        std::fs::create_dir_all(program.parent().expect("dossier")).expect("dossier");
        std::fs::write(&program, "ancien").expect("programme");

        let offer = offer_at(&serve(package, &sha256));
        let package = download(&offer, |_| {}).expect("téléchargement");
        replace(&package, &target, &offer.version).expect("remplacement");
        check(&program, VERSION).expect("nouveau programme");
        os::clean(&target);
        let files = std::fs::read_dir(&dir).expect("dossier").count();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(files, 1, "un reste traîne");
    }
}
