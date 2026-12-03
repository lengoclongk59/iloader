//! Headless helper for the cli-anything-iloader harness.
//!
//! Mirrors the Tauri commands in `src-tauri/src` (account, device, sideload)
//! without any GUI dependency. Every command prints exactly one JSON document
//! to stdout: `{"ok": true, "data": ...}` or `{"ok": false, "error": "..."}`.
//!
//! Secrets are never accepted on argv: the Apple ID password is read from the
//! `ILOADER_PASSWORD` environment variable, and the 2FA code from
//! `ILOADER_2FA_CODE` (or stdin when unset).
//!
//! With `--use-saved-login` the password is instead read from the OS keyring
//! entry the iloader GUI writes (service `iloader`, user = email). The helper
//! keeps its own anisette identity under `--data-dir` (sharing the GUI's made Apple reject
//! the login with -22410) and reuses the GUI's signing certificate through a read-only view
//! of its keyring storage, so it can never overwrite the GUI's certificate key.
//!
//! `--2fa-file <path>` (or `ILOADER_2FA_FILE`) makes the helper wait (up to 3 minutes) for a file to
//! appear holding the 2FA code, which is deleted after reading. This lets a
//! caller without an interactive stdin supply the code once Apple sends it.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, Instant},
};

use keyring::Entry;

use idevice::{
    IdeviceService,
    afc::opcode::AfcFopenMode,
    house_arrest::HouseArrestClient,
    installation_proxy::InstallationProxyClient,
    lockdown::LockdownClient,
    provider::{IdeviceProvider, UsbmuxdProvider},
    remote_pairing::{RemotePairingLockdownService, RpPairingFile},
    usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection},
};
use isideload::{
    anisette::{
        AnisetteClientInfo,
        remote_v3::{ANISETTE_STATE_KEY, RemoteV3AnisetteProvider},
    },
    auth::apple_account::{AppleAccount, TwoFactorCallbackParams, TwoFactorCallbackResponse},
    dev::{
        app_ids::AppIdsApi, certificates::CertificatesApi, developer_session::DeveloperSession,
    },
    sideload::{
        SideloaderBuilder,
        builder::{ExtensionsBehavior, ExtensionsBehaviorSelection, MaxCertsBehavior},
        sideloader::Sideloader,
    },
    util::{
        callbacks::{ExtensionsBehaviorCallbackBox, MaxCertsCallbackBox},
        fs_storage::FsStorage,
        keyring_storage::KeyringStorage,
        storage::SideloadingStorage,
    },
};
use rootcause::prelude::*;
use serde_json::{Value, json};

const DEFAULT_ANISETTE: &str = "ani.iloader.app";

type Sl = Sideloader<MaxCertsCallbackBox, ExtensionsBehaviorCallbackBox>;

struct Args {
    cmd: String,
    positional: Vec<String>,
    email: Option<String>,
    anisette: String,
    data_dir: PathBuf,
    udid: Option<String>,
    use_saved_login: bool,
    tfa_file: Option<PathBuf>,
    force: bool,
    embed_pairing: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let cmd = it.next().ok_or("missing command")?;
    let mut a = Args {
        cmd,
        positional: vec![],
        email: None,
        anisette: DEFAULT_ANISETTE.into(),
        // Anisette identity and certificate must outlive temp cleanups.
        data_dir: std::env::var_os("ILOADER_CLI_HOME")
            .map(|home| PathBuf::from(home).join("helper"))
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .or_else(|| std::env::var_os("HOME"))
                    .map(|home| {
                        PathBuf::from(home)
                            .join(".cli-anything-iloader")
                            .join("helper")
                    })
            })
            .unwrap_or_else(|| std::env::temp_dir().join("iloader-cli")),
        udid: None,
        use_saved_login: false,
        tfa_file: std::env::var_os("ILOADER_2FA_FILE").map(PathBuf::from),
        force: false,
        embed_pairing: false,
    };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--email" => a.email = it.next(),
            "--anisette" => a.anisette = it.next().ok_or("--anisette needs a value")?,
            "--data-dir" => a.data_dir = it.next().ok_or("--data-dir needs a value")?.into(),
            "--udid" => a.udid = it.next(),
            "--use-saved-login" => a.use_saved_login = true,
            "--2fa-file" => a.tfa_file = it.next().map(PathBuf::from),
            "--force" => a.force = true,
            "--embed-pairing" => a.embed_pairing = true,
            _ => a.positional.push(arg),
        }
    }
    Ok(a)
}

/// Read-only view of the GUI's keyring storage (service `iloader`).
///
/// The sideloader only ever writes one thing here, the certificate private key, and it does so
/// when it cannot find one. Refusing every write guarantees the helper can never replace the
/// key the GUI's certificate depends on.
struct ReadOnlyKeyringStorage {
    inner: KeyringStorage,
}

impl SideloadingStorage for ReadOnlyKeyringStorage {
    fn store(&self, key: &str, _value: &str) -> Result<(), Report> {
        Err(report!(
            "refusing to write {key} to the GUI keyring storage"
        ))
    }

    fn retrieve(&self, key: &str) -> Result<Option<String>, Report> {
        self.inner.retrieve(key)
    }

    fn store_data(&self, key: &str, _value: &[u8]) -> Result<(), Report> {
        Err(report!(
            "refusing to write {key} to the GUI keyring storage"
        ))
    }

    fn retrieve_data(&self, key: &str) -> Result<Option<Vec<u8>>, Report> {
        self.inner.retrieve_data(key)
    }

    fn delete(&self, key: &str) -> Result<(), Report> {
        Err(report!(
            "refusing to delete {key} from the GUI keyring storage"
        ))
    }
}

/// Waits up to three minutes for `path` to appear, then returns its contents and deletes it.
async fn wait_for_code_file(path: &Path) -> Result<String, Report> {
    let deadline: Instant = Instant::now() + Duration::from_secs(180);
    while Instant::now() < deadline {
        if let Ok(code) = std::fs::read_to_string(path) {
            if !code.trim().is_empty() {
                std::fs::remove_file(path)?;
                return Ok(code);
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Err(report!("timed out waiting for the 2FA code file"))
}

async fn login(a: &Args) -> Result<Sl, String> {
    let email = a
        .email
        .clone()
        .ok_or("--email is required for this command")?;
    let password: String = if a.use_saved_login {
        // Same entry the GUI's `login_stored` command reads; never printed or logged.
        Entry::new("iloader", &email)
            .and_then(|entry| entry.get_password())
            .map_err(|e| format!("no saved iloader login for {email} in the keyring: {e}"))?
    } else {
        std::env::var("ILOADER_PASSWORD").map_err(|_| "ILOADER_PASSWORD is not set".to_string())?
    };
    create_private_dir(&a.data_dir)?;

    let tfa_file: Option<PathBuf> = a.tfa_file.clone();
    let tfa = move |_params: TwoFactorCallbackParams| {
        let tfa_file = tfa_file.clone();
        Box::pin(async move {
            let code = match (std::env::var("ILOADER_2FA_CODE"), tfa_file) {
                (Ok(c), _) => c,
                (Err(_), Some(path)) => wait_for_code_file(&path).await?,
                (Err(_), None) => {
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line)?;
                    line
                }
            };
            Ok(TwoFactorCallbackResponse::SubmitCode(
                code.trim().to_string(),
            ))
        }) as std::pin::Pin<Box<dyn std::future::Future<Output = Result<_, Report>> + Send>>
    };

    let url = if a.anisette.starts_with("http") {
        a.anisette.clone()
    } else {
        format!("https://{}", a.anisette)
    };
    let storage = || Box::new(FsStorage::new(a.data_dir.clone()));
    // Mirror the GUI's client info override (see `account.rs` in src-tauri).
    let client_info = AnisetteClientInfo {
        client_info: "<MacBookPro13,3> <Mac OS X;10.12.6;16G29> \
                      <com.apple.AuthKit/1 (com.apple.akd/1.0)>"
            .to_string(),
        user_agent: "akd/1.0 CFNetwork/811.5.4 Darwin/16.7.0".to_string(),
    };
    let mut account = AppleAccount::builder(&email.to_lowercase())
        .anisette_provider(
            RemoteV3AnisetteProvider::default()
                .map_err(|e| format!("{e:?}"))?
                .set_serial_number("0".to_string())
                .set_storage(storage())
                .set_client_info_override(Some(client_info))
                .set_url(&url),
        )
        .login(&password, Box::new(tfa))
        .await
        .map_err(|e| format!("login failed: {e:?}"))?;
    let dev = DeveloperSession::from_account(&mut account)
        .await
        .map_err(|e| format!("developer session failed: {e:?}"))?;

    // Headless: never revoke certificates silently; abort instead.
    let max_certs: MaxCertsCallbackBox = Box::new(|_certs| Box::pin(async { Ok(None) }));
    // With the saved login, reuse the GUI's certificate (machine name "iloader", key in its
    // keyring) read-only instead of creating a second one, which free accounts cannot afford.
    let (machine_name, cert_storage): (&str, Box<dyn SideloadingStorage>) = if a.use_saved_login {
        (
            "iloader",
            Box::new(ReadOnlyKeyringStorage {
                inner: KeyringStorage::new("iloader".to_string()),
            }),
        )
    } else {
        ("iloader-cli", Box::new(FsStorage::new(a.data_dir.clone())))
    };
    Ok(SideloaderBuilder::new(dev, email.to_lowercase())
        .machine_name(machine_name.into())
        .storage(cert_storage)
        .extensions_behavior(ExtensionsBehaviorSelection::Fixed(
            ExtensionsBehavior::ReuseMain,
        ))
        .max_certs_behavior(MaxCertsBehavior::Prompt(max_certs))
        .build())
}

async fn list_devices(data_dir: &Path) -> Result<Value, String> {
    let mut mux = UsbmuxdConnection::default()
        .await
        .map_err(|e| format!("Failed to connect to usbmuxd: {e}"))?;
    let devs = mux
        .get_devices()
        .await
        .map_err(|e| format!("Failed to list devices: {e}"))?;
    let addr = UsbmuxdAddr::from_env_var().map_err(|e| e.to_string())?;
    let mut out = vec![];
    for d in devs {
        let conn = match d.connection_type {
            Connection::Usb => "USB",
            Connection::Network(_) => "Network",
            Connection::Unknown(_) => "Unknown",
        };
        let provider = d.to_provider(addr.clone(), "iloader-cli");
        let info = async {
            let mut lc = LockdownClient::connect(&provider)
                .await
                .map_err(|e| e.to_string())?;
            let name = lc
                .get_value(Some("DeviceName"), None)
                .await
                .map_err(|e| e.to_string())?;
            let ver = lc
                .get_value(Some("ProductVersion"), None)
                .await
                .map_err(|e| e.to_string())?;
            Ok::<_, String>((
                name.as_string().unwrap_or_default().to_string(),
                ver.as_string().unwrap_or_default().to_string(),
            ))
        }
        .await;
        out.push(match info {
            Ok((name, version)) => json!({
                "udid": d.udid, "id": d.device_id, "connectionType": conn,
                "name": name, "version": version,
                "rppairingCached": data_dir.join(rppairing_key(&d.udid)).is_file()}),
            Err(e) => json!({
                "udid": d.udid, "id": d.device_id, "connectionType": conn, "error": e}),
        });
    }
    Ok(json!(out))
}

async fn install(a: &Args) -> Result<Value, String> {
    let ipa = a.positional.first().ok_or("install needs an IPA path")?;
    let udid = a.udid.clone().ok_or("--udid is required")?;
    let mut mux = UsbmuxdConnection::default()
        .await
        .map_err(|e| e.to_string())?;
    let device = mux
        .get_device(&udid)
        .await
        .map_err(|e| format!("Failed to get device: {e}"))?;
    let provider = device.to_provider(
        UsbmuxdAddr::from_env_var().map_err(|e| e.to_string())?,
        "iloader-cli",
    );
    // isideload only embeds the pairing file into AltStore. For it, build the full file the GUI
    // embeds; that may wait for Trust on iOS 17.4+, so it is opt-in.
    let pairing_bytes = if a.embed_pairing {
        let mut bytes = Vec::new();
        plist::to_writer_xml(&mut bytes, &device_pairing(a).await?.file)
            .map_err(|e| e.to_string())?;
        bytes
    } else {
        let mut pairing = mux
            .get_pair_record(&udid)
            .await
            .map_err(|e| format!("Failed to get pairing record: {e}"))?;
        pairing.udid = Some(udid.clone());
        pairing.serialize().map_err(|e| e.to_string())?
    };
    let mut sl = login(a).await?;
    let special = sl
        .install_app(
            &provider,
            PathBuf::from(ipa),
            true,
            None::<fn(f32) -> std::future::Ready<()>>,
            Some(&pairing_bytes),
        )
        .await
        .map_err(|e| format!("install failed: {e:?}"))?;
    // Cached by install_app. The app is installed as `<IPA bundle id>.<team id>`, which tells
    // apart copies installed with different Apple IDs.
    let team = sl.get_team().await.map_err(|e| format!("{e:?}"))?;
    Ok(json!({
        "installed": ipa, "udid": udid, "special": special.is_some(), "teamId": team.team_id}))
}

async fn account_cmd(a: &Args) -> Result<Value, String> {
    let mut sl = login(a).await?;
    let team = sl.get_team().await.map_err(|e| format!("{e:?}"))?;
    let dev = sl.get_dev_session();
    match a.cmd.as_str() {
        "certs" => {
            let certs = dev
                .list_all_development_certs(&team, None)
                .await
                .map_err(|e| format!("{e:?}"))?;
            Ok(json!(
                certs
                    .into_iter()
                    .map(|c| json!({
                        "name": c.name, "certificateId": c.certificate_id,
                        "serialNumber": c.serial_number, "machineName": c.machine_name,
                        "machineId": c.machine_id}))
                    .collect::<Vec<_>>()
            ))
        }
        "revoke-cert" => {
            let serial = a
                .positional
                .first()
                .ok_or("revoke-cert needs a serial number")?;
            dev.revoke_development_cert(&team, serial, None)
                .await
                .map_err(|e| format!("{e:?}"))?;
            Ok(json!({"revoked": serial}))
        }
        "app-ids" => {
            let r = dev
                .list_app_ids(&team, None)
                .await
                .map_err(|e| format!("{e:?}"))?;
            Ok(json!({
                "maxQuantity": r.max_quantity,
                "availableQuantity": r.available_quantity,
                "appIds": r.app_ids.iter().map(|x| json!({
                    "appIdId": x.app_id_id, "identifier": x.identifier, "name": x.name,
                })).collect::<Vec<_>>()}))
        }
        _ => {
            let id = a
                .positional
                .first()
                .ok_or("delete-app-id needs an app id id")?;
            dev.delete_app_id(&team, id, None)
                .await
                .map_err(|e| format!("{e:?}"))?;
            Ok(json!({"deleted": id}))
        }
    }
}

/// Sign an IPA for the team without a device attached and return the signed bundle's
/// path (a temp dir), so it can be packed and installed elsewhere. With `--udid` the
/// device is registered on the team first, as `install` does, so the profile names it.
async fn sign(a: &Args) -> Result<Value, String> {
    use isideload::dev::devices::DevicesApi;
    let ipa = a.positional.first().ok_or("sign needs an IPA path")?;
    let mut sl = login(a).await?;
    let team = sl.get_team().await.map_err(|e| format!("{e:?}"))?;
    if let Some(udid) = &a.udid {
        sl.get_dev_session()
            .ensure_device_registered(&team, "iPhone", udid, None)
            .await
            .map_err(|e| format!("device registration failed: {e:?}"))?;
    }
    let (app, special) = sl
        .sign_app(
            PathBuf::from(ipa),
            Some(team),
            true,
            None::<fn(f32) -> std::future::Ready<()>>,
            None,
            a.udid.as_deref(),
        )
        .await
        .map_err(|e| format!("sign failed: {e:?}"))?;
    Ok(json!({"signed_app": app, "special": special.is_some()}))
}

/// A device's pairing file, with the connection it was built over.
struct DevicePairing {
    udid: String,
    provider: UsbmuxdProvider,
    file: plist::Dictionary,
    version: String,
    has_rppairing: bool,
}

/// Connects to usbmuxd and returns the connection with a provider for the device `udid`.
async fn connect_device(udid: &str) -> Result<(UsbmuxdConnection, UsbmuxdProvider), String> {
    let mut mux = UsbmuxdConnection::default()
        .await
        .map_err(|e| e.to_string())?;
    let device = mux
        .get_device(udid)
        .await
        .map_err(|e| format!("Failed to get device: {e}"))?;
    let provider = device.to_provider(
        UsbmuxdAddr::from_env_var().map_err(|e| e.to_string())?,
        "iloader-cli",
    );
    Ok((mux, provider))
}

/// Builds the device's pairing file as the GUI does (`pairing_file` in src-tauri): the
/// lockdown pair record with wifi debugging enabled, merged with a RemotePairing record on
/// iOS 17.4 and later.
async fn device_pairing(a: &Args) -> Result<DevicePairing, String> {
    let udid = a.udid.clone().ok_or("--udid is required")?;
    let (mut mux, provider) = connect_device(&udid).await?;
    let mut pairing = mux
        .get_pair_record(&udid)
        .await
        .map_err(|e| format!("Failed to get pairing record: {e}"))?;
    pairing.udid = Some(udid.clone());

    let mut lc = LockdownClient::connect(&provider)
        .await
        .map_err(|e| format!("Failed to connect to lockdown: {e}"))?;
    lc.start_session(&pairing)
        .await
        .map_err(|e| format!("Failed to start lockdown session: {e}"))?;
    lc.set_value(
        "EnableWifiDebugging",
        true.into(),
        Some("com.apple.mobile.wireless_lockdown"),
    )
    .await
    .map_err(|e| format!("Failed to enable wifi debugging: {e}"))?;
    let version: String = lc
        .get_value(Some("ProductVersion"), None)
        .await
        .map_err(|e| format!("Failed to read iOS version: {e}"))?
        .as_string()
        .unwrap_or_default()
        .to_string();

    let mut file: plist::Dictionary =
        plist::from_bytes(&pairing.serialize().map_err(|e| e.to_string())?)
            .map_err(|e| format!("Failed to parse pairing record: {e}"))?;
    // RemotePairing exists only on iOS 17.4+.
    let has_rppairing = !is_ios_version_below(&version, 17, 4);
    if has_rppairing {
        file.extend(rppairing(&a.data_dir, &udid, &provider).await?);
    }
    Ok(DevicePairing {
        udid,
        provider,
        file,
        version,
        has_rppairing,
    })
}

/// Writes the device's pairing file to the output path, like the GUI's Export button.
async fn export_pairing(a: &Args) -> Result<Value, String> {
    let out = a
        .positional
        .first()
        .ok_or("export-pairing needs an output path")?;
    let pairing = device_pairing(a).await?;
    let mut writer = std::io::BufWriter::new(create_private_file(Path::new(out), a.force)?);
    plist::to_writer_xml(&mut writer, &pairing.file)
        .map_err(|e| format!("Failed to write pairing file: {e}"))?;
    // Like plist::to_file_xml: network filesystems may only report errors on sync.
    writer
        .into_inner()
        .map_err(|e| format!("Failed to write pairing file: {e}"))?
        .sync_all()
        .map_err(|e| format!("Failed to write pairing file: {e}"))?;
    Ok(json!({
        "exported": out, "udid": pairing.udid, "version": pairing.version,
        "rppairing": pairing.has_rppairing}))
}

/// Apps that read a pairing file, with the path(s) under their Documents folder where it
/// goes (`;`-separated). Same list as `PAIRING_APPS` in src-tauri's `pairing.rs`.
const PAIRING_APPS: &[(&str, &str)] = &[
    (
        "SideStore",
        "ALTPairingFile.mobiledevicepairing;PairingFile_RemoteRP.plist;PairingFile_Lockdown.plist",
    ),
    (
        "LiveContainer",
        "SideStore/Documents/ALTPairingFile.mobiledevicepairing",
    ),
    ("Feather", "pairingFile.plist"),
    ("StikDebug", "pairingFile.plist"),
    ("StikDebug (Sideloaded)", "pairingFile.plist"),
    ("StikTest", "stiktest_pairing.plist"),
    ("Protokolle", "pairingFile.plist"),
    ("Antrag", "pairingFile.plist"),
    ("SparseBox", "pairingFile.plist"),
    ("StikStore", "pairingFile.plist"),
    ("ByeTunes", "pairing file/pairingFile.plist"),
    ("Reynard", "pairingFile.plist"),
    ("PanicAnalyzer", "pairingFile.plist"),
];

struct PairingApp {
    name: String,
    bundle_id: String,
    path: &'static str,
}

/// Lists the installed apps from `PAIRING_APPS` (`installed_pairing_apps` in src-tauri).
async fn installed_pairing_apps(provider: &UsbmuxdProvider) -> Result<Vec<PairingApp>, String> {
    let mut proxy = InstallationProxyClient::connect(provider)
        .await
        .map_err(|e| format!("Failed to connect to installation proxy: {e}"))?;
    let apps = proxy
        .get_apps(Some("User"), None)
        .await
        .map_err(|e| format!("Failed to get installed apps: {e}"))?;
    Ok(match_pairing_apps(&apps))
}

/// Picks the apps from `PAIRING_APPS` out of installation proxy's `bundle id -> Info.plist`
/// map, ordered as `PAIRING_APPS` and then by bundle id. Apps are matched by display name
/// (bundle name when there is none); sideloaded StikDebug builds get their own entry, as in
/// the GUI. Unlike the GUI, apps sharing a name are all kept rather than one picked at random.
fn match_pairing_apps(installed: &HashMap<String, plist::Value>) -> Vec<PairingApp> {
    let mut found: Vec<(usize, PairingApp)> = Vec::new();
    for (bundle_id, info) in installed {
        let Some(name) = info.as_dictionary().and_then(|x| {
            x.get("CFBundleDisplayName")
                .or_else(|| x.get("CFBundleName"))
                .and_then(|x| x.as_string())
        }) else {
            continue;
        };
        let name = if bundle_id.contains("com.stik.stikdebug") {
            format!("{name} (Sideloaded)")
        } else {
            name.to_string()
        };
        let known = PAIRING_APPS
            .iter()
            .enumerate()
            .find(|(_, (known, _))| *known == name);
        if let Some((rank, (_, path))) = known {
            found.push((
                rank,
                PairingApp {
                    name,
                    bundle_id: bundle_id.clone(),
                    path,
                },
            ));
        }
    }
    found.sort_by(|(a_rank, a), (b_rank, b)| (a_rank, &a.bundle_id).cmp(&(b_rank, &b.bundle_id)));
    found.into_iter().map(|(_, app)| app).collect()
}

/// Finds the app `target` names among `apps`: by bundle id, or by a name exactly one of
/// them has.
fn find_pairing_app(apps: Vec<PairingApp>, target: &str) -> Result<PairingApp, String> {
    let mut matches: Vec<PairingApp> = apps
        .into_iter()
        .filter(|x| x.bundle_id == target || x.name == target)
        .collect();
    if matches.len() > 1 {
        let ids: Vec<&str> = matches.iter().map(|x| x.bundle_id.as_str()).collect();
        return Err(format!(
            "{} apps are named {target}; pass one of these bundle ids instead: {}",
            ids.len(),
            ids.join(", ")
        ));
    }
    matches
        .pop()
        .ok_or_else(|| format!("{target} is not an installed pairing app (see pairing-apps)"))
}

async fn pairing_apps(a: &Args) -> Result<Value, String> {
    let udid = a.udid.clone().ok_or("--udid is required")?;
    let (_mux, provider) = connect_device(&udid).await?;
    let apps = installed_pairing_apps(&provider).await?;
    Ok(json!(
        apps.iter()
            .map(|x| json!({"name": x.name, "bundleId": x.bundle_id, "path": x.path}))
            .collect::<Vec<_>>()
    ))
}

/// Writes the device's pairing file into an installed app's Documents folder, like the
/// GUI's Place button (`place_pairing_cmd` in src-tauri). The app is matched by its name
/// from `pairing-apps` or its bundle id.
async fn place_pairing(a: &Args) -> Result<Value, String> {
    let target = a
        .positional
        .first()
        .ok_or("place-pairing needs an app name or bundle id")?;
    let udid = a.udid.clone().ok_or("--udid is required")?;
    // Resolve the app first: pairing enables wifi debugging and may prompt Trust on the device.
    let (_mux, provider) = connect_device(&udid).await?;
    let app = find_pairing_app(installed_pairing_apps(&provider).await?, target)?;
    let pairing = device_pairing(a).await?;
    let mut bytes = Vec::new();
    plist::to_writer_xml(&mut bytes, &pairing.file).map_err(|e| e.to_string())?;

    let house_arrest = HouseArrestClient::connect(&pairing.provider)
        .await
        .map_err(|e| format!("Failed to connect to house arrest: {e}"))?;
    let mut afc = house_arrest
        .vend_documents(app.bundle_id.clone())
        .await
        .map_err(|e| format!("Failed to vend documents: {e}"))?;
    let paths: Vec<&str> = app
        .path
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    for path in &paths {
        let dir = path.rsplit_once('/').map(|x| x.0).unwrap_or("");
        afc.mk_dir(format!("/Documents/{dir}"))
            .await
            .map_err(|e| format!("Failed to create Documents directory: {e}"))?;
        let mut file = afc
            .open(format!("/Documents/{path}"), AfcFopenMode::Wr)
            .await
            .map_err(|e| format!("Failed to open file on device: {e}"))?;
        // Close even after a failed write: idevice prints to stdout when an open file is dropped.
        let written = file.write_entire(&bytes).await;
        let closed = file.close().await;
        written.map_err(|e| format!("Failed to write pairing file: {e}"))?;
        closed.map_err(|e| format!("Failed to close file: {e}"))?;
    }
    Ok(json!({
        "placed": app.name, "bundleId": app.bundle_id, "paths": paths,
        "udid": pairing.udid, "rppairing": pairing.has_rppairing}))
}

/// Returns the RemotePairing record cached in `data_dir` for `udid`, pairing a new one when
/// none is cached or the cached one is unreadable. Caching it (and the host label it was
/// made under) keeps repeat exports from piling up host pairings on the device. The cache
/// is the helper's own; the GUI keeps its record in the OS keyring.
async fn rppairing(
    data_dir: &Path,
    udid: &str,
    provider: &dyn IdeviceProvider,
) -> Result<plist::Dictionary, String> {
    create_private_dir(data_dir)?;
    let storage = FsStorage::new(data_dir.to_path_buf());
    let cache_key = rppairing_key(udid);
    if let Some(cached) = storage
        .retrieve_data(&cache_key)
        .map_err(|e| format!("Failed to read cached RPPairing: {e:?}"))?
    {
        match plist::from_bytes(&cached) {
            Ok(dict) => return Ok(dict),
            Err(e) => eprintln!("Cached RPPairing is invalid, regenerating: {e}"),
        }
    }

    let label_key = format!("host_label_{udid}");
    let hostname = match storage
        .retrieve_data(&label_key)
        .map_err(|e| format!("Failed to read pairing hostname: {e:?}"))?
    {
        Some(bytes) => String::from_utf8(bytes)
            .map_err(|e| format!("Stored pairing hostname is invalid: {e}"))?,
        None => {
            let hostname = new_host_label();
            storage
                .store_data(&label_key, hostname.as_bytes())
                .map_err(|e| format!("Failed to store pairing hostname: {e:?}"))?;
            hostname
        }
    };

    let service = RemotePairingLockdownService::connect(provider)
        .await
        .map_err(|e| format!("Failed to connect to remote pairing: {e}"))?;
    let mut client = service
        .into_client(&hostname)
        .map_err(|e| format!("Failed to start remote pairing: {e}"))?;
    let mut file = RpPairingFile::generate(&hostname);
    client
        .connect(&mut file, async || "000000".to_string())
        .await
        .map_err(|e| format!("Remote pairing failed: {e}"))?;
    let bytes = file.to_bytes();
    let dict = plist::from_bytes(&bytes).map_err(|e| format!("Invalid RPPairing plist: {e}"))?;
    storage
        .store_data(&cache_key, &bytes)
        .map_err(|e| format!("Failed to cache RPPairing: {e:?}"))?;
    Ok(dict)
}

/// Storage key of the cached RemotePairing record (same key the GUI uses in its keyring).
fn rppairing_key(udid: &str) -> String {
    format!("rppairing1.1_file_{udid}")
}

fn new_host_label() -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("iloader-{}", &id[..6])
}

/// Creates `dir` and its parents, then makes `dir` private to the user on Unix: it holds the
/// certificate private key, the anisette identity and RemotePairing keys. On Windows nothing
/// is changed: it inherits its folder's ACL, private under the default `%USERPROFILE%` path.
fn create_private_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("Failed to create {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("Failed to make {} private: {e}", dir.display()))?;
    }
    Ok(())
}

/// Creates `path` for writing a secret, readable only by the user on Unix (on Windows it
/// inherits its folder's ACL). An existing path, a dangling symlink included, is refused
/// atomically unless `overwrite`, which replaces it rather than writing into it, so a file
/// that cannot be replaced is left intact and a planted symlink is never followed.
fn create_private_file(path: &Path, overwrite: bool) -> Result<std::fs::File, String> {
    if overwrite {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!("Failed to replace {}: {e}", path.display()));
            }
            _ => {}
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => {
            format!("{} exists; pass --force to overwrite", path.display())
        }
        _ => format!("Failed to create {}: {e}", path.display()),
    })
}

/// Removes `key` from the helper's file storage; returns whether it existed.
fn remove_stored(data_dir: &Path, key: &str) -> Result<bool, String> {
    match std::fs::remove_file(data_dir.join(key)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("Failed to delete {key}: {e}")),
    }
}

/// Forgets the cached RemotePairing record and rotates the host label, like the GUI's
/// `delete_stored_rppairing`, so the next export pairs afresh under a new name.
fn reset_pairing(a: &Args) -> Result<Value, String> {
    let udid = a.udid.clone().ok_or("--udid is required")?;
    let deleted = remove_stored(&a.data_dir, &rppairing_key(&udid))?;
    let storage = FsStorage::new(a.data_dir.clone());
    let hostname = new_host_label();
    storage
        .store_data(&format!("host_label_{udid}"), hostname.as_bytes())
        .map_err(|e| format!("Failed to rotate pairing hostname: {e:?}"))?;
    Ok(json!({"udid": udid, "deleted": deleted, "hostLabel": hostname}))
}

/// Compares the leading digits of the first two components of an iOS version string,
/// treating missing or non-numeric components as 0 (as src-tauri's `pairing.rs` does).
fn is_ios_version_below(version: &str, major: u32, minor: u32) -> bool {
    let mut parts = version.split('.').map(|part| {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<u32>().unwrap_or(0)
    });
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) < (major, minor)
}

async fn run(a: &Args) -> Result<Value, String> {
    match a.cmd.as_str() {
        "devices" => list_devices(&a.data_dir).await,
        "reset-pairing" => reset_pairing(a),
        // Only the helper's own anisette identity; the GUI's keyring entry is left alone.
        "reset-anisette" => remove_stored(&a.data_dir, ANISETTE_STATE_KEY)
            .map(|deleted| json!({"deleted": deleted})),
        "install" => install(a).await,
        "export-pairing" => export_pairing(a).await,
        "pairing-apps" => pairing_apps(a).await,
        "place-pairing" => place_pairing(a).await,
        "sign" => sign(a).await,
        "certs" | "revoke-cert" | "app-ids" | "delete-app-id" => account_cmd(a).await,
        other => Err(format!("unknown command: {other}")),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    // Both `ring` and `aws-lc-rs` are in the dependency tree, so rustls cannot pick a default
    // provider itself and would panic when provisioning anisette over a websocket.
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("no other rustls CryptoProvider is installed this early in main");
    // Opt-in diagnostics: `RUST_LOG=isideload=debug` logs to stderr, never stdout.
    if std::env::var_os("RUST_LOG").is_some() {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_writer(std::io::stderr)
            .init();
    }
    let res = match parse_args() {
        Ok(a) => run(&a).await,
        Err(e) => Err(e),
    };
    match res {
        Ok(data) => {
            println!("{}", json!({"ok": true, "data": data}));
            ExitCode::SUCCESS
        }
        Err(e) => {
            println!("{}", json!({"ok": false, "error": e}));
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::create_private_dir;
    use super::create_private_file;
    use super::find_pairing_app;
    use super::is_ios_version_below;
    use super::match_pairing_apps;
    use super::remove_stored;

    fn info(key: &str, name: &str) -> plist::Value {
        let mut dict = plist::Dictionary::new();
        dict.insert(key.to_string(), name.into());
        plist::Value::Dictionary(dict)
    }

    fn installed() -> HashMap<String, plist::Value> {
        HashMap::from([
            (
                "com.stik.stikdebug.TEAM".into(),
                info("CFBundleDisplayName", "StikDebug"),
            ),
            (
                "com.other.stik".into(),
                info("CFBundleDisplayName", "StikDebug"),
            ),
            (
                "com.SideStore.SideStore.B".into(),
                info("CFBundleDisplayName", "SideStore"),
            ),
            (
                "com.SideStore.SideStore.A".into(),
                info("CFBundleName", "SideStore"),
            ),
            (
                "com.example.notes".into(),
                info("CFBundleDisplayName", "Notes"),
            ),
            // Last in PAIRING_APPS, but first by bundle id and by name.
            (
                "com.AAA.panic".into(),
                info("CFBundleDisplayName", "PanicAnalyzer"),
            ),
            (
                "com.example.unnamed".into(),
                plist::Dictionary::new().into(),
            ),
        ])
    }

    #[test]
    fn match_pairing_apps_keeps_every_copy_in_list_order() {
        let apps = match_pairing_apps(&installed());
        let got: Vec<(&str, &str, &str)> = apps
            .iter()
            .map(|x| (x.name.as_str(), x.bundle_id.as_str(), x.path))
            .collect();
        assert_eq!(
            got,
            [
                (
                    "SideStore",
                    "com.SideStore.SideStore.A",
                    "ALTPairingFile.mobiledevicepairing;PairingFile_RemoteRP.plist;PairingFile_Lockdown.plist"
                ),
                (
                    "SideStore",
                    "com.SideStore.SideStore.B",
                    "ALTPairingFile.mobiledevicepairing;PairingFile_RemoteRP.plist;PairingFile_Lockdown.plist"
                ),
                ("StikDebug", "com.other.stik", "pairingFile.plist"),
                (
                    "StikDebug (Sideloaded)",
                    "com.stik.stikdebug.TEAM",
                    "pairingFile.plist"
                ),
                ("PanicAnalyzer", "com.AAA.panic", "pairingFile.plist"),
            ],
            "unknown and unnamed apps are skipped, not an error"
        );
    }

    #[test]
    fn find_pairing_app_by_bundle_id_or_unique_name() {
        let by_id = find_pairing_app(
            match_pairing_apps(&installed()),
            "com.SideStore.SideStore.B",
        );
        assert_eq!(
            by_id.map(|x| x.bundle_id).as_deref(),
            Ok("com.SideStore.SideStore.B")
        );
        let by_name = find_pairing_app(match_pairing_apps(&installed()), "StikDebug");
        assert_eq!(
            by_name.map(|x| x.bundle_id).as_deref(),
            Ok("com.other.stik")
        );

        let shared = find_pairing_app(match_pairing_apps(&installed()), "SideStore")
            .err()
            .expect("two apps are named SideStore");
        assert!(
            shared.contains("com.SideStore.SideStore.A")
                && shared.contains("com.SideStore.SideStore.B"),
            "an ambiguous name must list the bundle ids to choose from, got: {shared}"
        );
        assert!(find_pairing_app(match_pairing_apps(&installed()), "Notes").is_err());
    }

    #[test]
    fn create_private_file_refuses_existing_path_unless_overwriting() {
        let dir =
            std::env::temp_dir().join(format!("iloader-helper-private-{}", std::process::id()));
        create_private_dir(&dir).expect("temp dir is writable");
        let path = dir.join("pairingFile.plist");
        std::fs::write(&path, b"keep me").expect("temp dir is writable");

        let refused = create_private_file(&path, false)
            .err()
            .expect("an existing file must not be overwritten without --force");
        assert!(refused.contains("--force"), "got: {refused}");
        assert_eq!(std::fs::read(&path).expect("file is readable"), b"keep me");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // An existing world-readable file must not keep its mode when replaced.
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
                .expect("own file");
        }
        drop(create_private_file(&path, true).expect("--force overwrites"));
        assert!(
            std::fs::read(&path).expect("file is readable").is_empty(),
            "overwriting replaces the old contents"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &std::path::Path| {
                std::fs::metadata(p).expect("exists").permissions().mode() & 0o777
            };
            assert_eq!(mode(&dir), 0o700, "the data dir holds private keys");
            assert_eq!(mode(&path), 0o600, "the pairing file grants device access");
        }
        std::fs::remove_dir_all(&dir).expect("temp dir is removable");
    }

    #[test]
    fn remove_stored_reports_whether_the_key_existed() {
        let dir = std::env::temp_dir().join(format!("iloader-helper-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir is writable");
        std::fs::write(dir.join("anisette_state"), b"x").expect("temp dir is writable");
        assert_eq!(remove_stored(&dir, "anisette_state"), Ok(true));
        assert_eq!(
            remove_stored(&dir, "anisette_state"),
            Ok(false),
            "a missing key is not an error, so resetting twice must succeed"
        );
        std::fs::remove_dir_all(&dir).expect("temp dir is removable");
    }

    #[test]
    fn version_threshold_for_rppairing() {
        assert!(is_ios_version_below("17.3.1", 17, 4));
        assert!(is_ios_version_below("16.7", 17, 4));
        assert!(!is_ios_version_below("17.4", 17, 4));
        assert!(!is_ios_version_below("18.0b2", 17, 4));
        assert!(
            is_ios_version_below("", 17, 4),
            "an unknown version must skip RPPairing"
        );
    }
}
