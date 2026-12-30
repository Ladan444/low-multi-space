//! Opt-in updater for official Windows x64 release builds.
//!
//! The release metadata and asset are fetched over HTTPS from allowlisted GitHub
//! hosts. Installation requires the size and SHA-256 digest from release metadata.
//! Network, file I/O and executable replacement run on a worker, not in egui.

use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use reqwest::{StatusCode, Url, blocking::Client, redirect::Policy};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

const REPO: &str = "Ladan444/low-multi-space";
const ASSET: &str = "low-multi-space-windows-x86_64.exe";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_METADATA: u64 = 512 * 1024;
const MAX_DOWNLOAD: u64 = 128 * 1024 * 1024;

type Result<T> = std::result::Result<T, String>;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    size: u64,
    digest: Option<String>,
}

struct Update {
    version: Version,
    size: u64,
    digest: [u8; 32],
}

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Checking,
    Current,
    Available(Update),
    Installing,
    Installed(Version),
    Error(String),
}

#[derive(Default)]
pub struct Updater {
    open: bool,
    state: State,
    pending: Option<Receiver<Result<State>>>,
}

impl Updater {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn button(&mut self, ui: &mut egui::Ui) {
        if ui.button("Обновления").clicked() {
            self.open = true;
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        if let Some(pending) = &self.pending {
            match pending.try_recv() {
                Ok(state) => {
                    self.pending = None;
                    self.state = state.unwrap_or_else(State::Error);
                }
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.state =
                        State::Error("Задача обновления завершилась без результата".to_owned());
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if matches!(self.state, State::Installing)
            && ctx.input(|input| input.viewport().close_requested())
        {
            // Keep this process alive through the final on-disk replacement.
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.open = true;
        }
        if !self.open {
            return;
        }

        let mut check = false;
        let mut install = false;
        let mut close = false;
        let mut exit = false;
        let modal = egui::Modal::new(egui::Id::unique("lms-updates")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 64.0).clamp(120.0, 420.0));
            ui.heading("Обновления");
            ui.label(format!("Текущая версия: {CURRENT_VERSION}"));
            ui.separator();
            match &self.state {
                State::Idle => {
                    ui.label("Проверить новые версии в GitHub Releases.");
                }
                State::Checking => {
                    ui.label("Проверяю GitHub Releases…");
                }
                State::Current => {
                    ui.label("Более новой стабильной версии нет.");
                }
                State::Available(update) => {
                    ui.label(format!("Доступна версия {} · {:.1} МиБ", update.version, update.size as f64 / 1_048_576.0));
                    ui.label("Приложение проверит скачанный файл перед установкой. Новая версия запустится при следующем открытии.");
                }
                State::Installing => {
                    ui.label("Скачиваю, проверяю и устанавливаю обновление…");
                }
                State::Installed(version) => {
                    ui.label(format!("Версия {version} установлена. Закройте приложение и откройте его снова."));
                }
                State::Error(reason) => {
                    ui.label(format!("Ошибка обновления: {reason}"));
                }
            }
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                match self.state {
                    State::Idle | State::Current | State::Error(_) => {
                        check = ui.button("Проверить").clicked();
                    }
                    State::Available(_) => {
                        install = ui.button("Скачать и установить").clicked();
                    }
                    State::Installed(_) => {
                        exit = ui.button("Закрыть приложение").clicked();
                    }
                    State::Checking | State::Installing => {}
                }
                close = ui.button("Закрыть окно").clicked();
            });
        });
        if modal.should_close() || close {
            self.open = false;
        }
        if exit {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if check {
            self.start(ctx, State::Checking, || {
                check_for_update().map(|update| update.map_or(State::Current, State::Available))
            });
        } else if install && let State::Available(update) = std::mem::take(&mut self.state) {
            self.start(ctx, State::Installing, move || {
                install_update(update).map(State::Installed)
            });
        }
    }

    fn start(
        &mut self,
        ctx: &egui::Context,
        state: State,
        work: impl FnOnce() -> Result<State> + Send + 'static,
    ) {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        match std::thread::Builder::new()
            .name("lms-updater".to_owned())
            .spawn(move || {
                let _ = tx.send(work());
                ctx.request_repaint();
            }) {
            Ok(_) => {
                self.state = state;
                self.pending = Some(rx);
            }
            Err(err) => {
                self.state = State::Error(format!("Не удалось запустить обновление: {err}"))
            }
        }
    }
}

fn github_client() -> Result<Client> {
    Client::builder()
        .https_only(true)
        .tls_backend_native()
        .user_agent(concat!("low-multi-space/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(180))
        .redirect(Policy::custom(|hop| {
            if hop.previous().len() < 4 && allowed_redirect(hop.url()) {
                hop.follow()
            } else {
                hop.error("unexpected GitHub redirect")
            }
        }))
        .build()
        .map_err(http_error)
}

fn allowed_redirect(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(
            url.host_str(),
            Some(
                "github.com"
                    | "release-assets.githubusercontent.com"
                    | "objects.githubusercontent.com"
            )
        )
}

fn http_error(err: reqwest::Error) -> String {
    // Redirect URLs can carry short-lived download credentials.
    err.without_url().to_string()
}

fn check_for_update() -> Result<Option<Update>> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let response = github_client()?
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .map_err(http_error)?;
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let response = response.error_for_status().map_err(http_error)?;
    let mut bytes = Vec::new();
    response
        .take(MAX_METADATA + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| err.to_string())?;
    if bytes.len() as u64 > MAX_METADATA {
        return Err("Ответ GitHub слишком большой".to_owned());
    }
    let release = serde_json::from_slice(&bytes)
        .map_err(|err| format!("Некорректный ответ GitHub: {err}"))?;
    let current = Version::parse(CURRENT_VERSION).map_err(|err| err.to_string())?;
    select_update(&current, release)
}

fn select_update(current: &Version, release: Release) -> Result<Option<Update>> {
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let version = release
        .tag_name
        .strip_prefix('v')
        .and_then(|tag| Version::parse(tag).ok())
        .filter(|version| version.pre.is_empty() && version.build.is_empty())
        .ok_or_else(|| "Тег релиза не соответствует формату vX.Y.Z".to_owned())?;
    if version <= *current {
        return Ok(None);
    }
    let asset = release
        .assets
        .into_iter()
        .find(|asset| asset.name == ASSET && asset.state == "uploaded")
        .ok_or_else(|| "Релиз не содержит готовой сборки для Windows x64".to_owned())?;
    if !(1..=MAX_DOWNLOAD).contains(&asset.size) {
        return Err("Недопустимый размер файла обновления".to_owned());
    }
    let digest = asset
        .digest
        .as_deref()
        .and_then(parse_digest)
        .ok_or_else(|| "GitHub не предоставил корректный SHA-256 файла".to_owned())?;
    Ok(Some(Update {
        version,
        size: asset.size,
        digest,
    }))
}

fn parse_digest(value: &str) -> Option<[u8; 32]> {
    let hex = value.strip_prefix("sha256:")?;
    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut digest = [0; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(digest)
}

fn install_update(update: Update) -> Result<Version> {
    // Construct the URL from the configured repository, a parsed numeric tag,
    // and the exact platform asset name, not from URLs supplied in JSON.
    let url = format!(
        "https://github.com/{REPO}/releases/download/v{}/{ASSET}",
        update.version
    );
    let response = github_client()?
        .get(url)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(http_error)?;
    if response
        .content_length()
        .is_some_and(|size| size != update.size)
    {
        return Err("Размер загрузки отличается от размера релиза".to_owned());
    }
    let exe = std::env::current_exe().map_err(|err| err.to_string())?;
    let directory = exe
        .parent()
        .ok_or_else(|| "Не найдена папка приложения".to_owned())?;
    // Stage beside the executable so both renames stay on the same volume.
    let mut candidate = tempfile::Builder::new()
        .prefix(".lms-update-")
        .tempfile_in(directory)
        .map_err(|err| format!("Папка приложения недоступна для записи: {err}"))?;
    verify_and_write(response, candidate.as_file_mut(), &update)?;
    candidate
        .as_file()
        .sync_all()
        .map_err(|err| err.to_string())?;
    replace_executable(&exe, candidate.into_temp_path())?;
    Ok(update.version)
}

fn replace_executable(exe: &Path, candidate: tempfile::TempPath) -> Result<()> {
    let backup = exe.with_added_extension("previous");
    // Windows allows moving a running executable, but cannot delete the
    // loaded image. Keep one previous copy for rollback or manual recovery.
    fs::rename(exe, &backup)
        .map_err(|err| format!("Не удалось сохранить предыдущую версию: {err}"))?;
    if let Err(err) = candidate.persist_noclobber(exe) {
        return match fs::rename(&backup, exe) {
            Ok(()) => Err(format!(
                "Не удалось установить файл; предыдущая версия восстановлена: {err}"
            )),
            Err(restore) => Err(format!(
                "Не удалось установить файл ({err}) или восстановить его ({restore}). Резервная копия: {}",
                backup.display()
            )),
        };
    }
    Ok(())
}

fn verify_and_write(source: impl Read, mut target: impl Write, update: &Update) -> Result<()> {
    let mut source = source.take(update.size + 1);
    let mut size = 0;
    let mut sha = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.to_string()),
        };
        size += count as u64;
        if size > update.size {
            return Err("Получено больше данных, чем указано в релизе".to_owned());
        }
        sha.update(&buffer[..count]);
        target
            .write_all(&buffer[..count])
            .map_err(|err| err.to_string())?;
    }
    if size != update.size || <[u8; 32]>::from(sha.finalize()) != update.digest {
        return Err("Файл не прошёл проверку размера или SHA-256; установка отменена".to_owned());
    }
    target.flush().map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_newer_stable_release_with_a_verified_asset_is_selected() {
        fn release(tag: &str, digest: Option<String>) -> Release {
            Release {
                tag_name: tag.to_owned(),
                draft: false,
                prerelease: false,
                assets: vec![Asset {
                    name: ASSET.to_owned(),
                    state: "uploaded".to_owned(),
                    size: 3,
                    digest,
                }],
            }
        }
        let current = Version::new(0, 1, 1);
        assert!(
            select_update(&current, release("v0.1.0", None))
                .expect("older")
                .is_none()
        );
        assert!(
            select_update(&current, release("v0.1.1", None))
                .expect("equal")
                .is_none()
        );
        assert!(select_update(&current, release("v0.1.2", None)).is_err());
        assert!(select_update(&current, release("v0.1.2-rc.1", None)).is_err());
        let update = select_update(
            &current,
            release("v0.1.2", Some(format!("sha256:{}", "aa".repeat(32)))),
        )
        .expect("valid release")
        .expect("newer");
        assert_eq!(update.digest, [0xaa; 32]);
    }

    #[test]
    fn truncated_oversized_or_changed_payloads_fail_verification() {
        let good = b"abc";
        let update = Update {
            version: Version::new(0, 1, 2),
            size: 3,
            digest: Sha256::digest(good).into(),
        };
        let mut target = Vec::new();
        verify_and_write(good.as_slice(), &mut target, &update).expect("valid download");
        assert_eq!(target, good);
        for data in [b"ab".as_slice(), b"abcd", b"xyz"] {
            assert!(verify_and_write(data, Vec::new(), &update).is_err());
        }
    }

    #[test]
    fn replacement_keeps_previous_copy_and_rolls_back_on_failure() {
        let directory = tempfile::tempdir().expect("test directory");
        let exe = directory.path().join("app.exe");
        let backup = exe.with_added_extension("previous");
        fs::write(&exe, b"old").expect("original file");
        let mut candidate = tempfile::NamedTempFile::new_in(directory.path()).expect("staged file");
        candidate.write_all(b"new").expect("new file");
        replace_executable(&exe, candidate.into_temp_path()).expect("replace");
        assert_eq!(fs::read(&exe).expect("installed file"), b"new");
        assert_eq!(fs::read(&backup).expect("backup file"), b"old");

        let missing = tempfile::NamedTempFile::new_in(directory.path())
            .expect("staged file")
            .into_temp_path();
        fs::remove_file(&missing).expect("remove staged file");
        assert!(replace_executable(&exe, missing).is_err());
        assert_eq!(fs::read(&exe).expect("restored file"), b"new");
    }

    #[test]
    fn redirects_only_follow_expected_https_hosts() {
        assert!(allowed_redirect(
            &Url::parse("https://release-assets.githubusercontent.com/a").expect("valid")
        ));
        for bad in [
            "http://github.com/a",
            "https://github.com.example.org/a",
            "https://user@github.com/a",
            "https://github.com:8443/a",
        ] {
            assert!(!allowed_redirect(&Url::parse(bad).expect("valid syntax")));
        }
    }
}
