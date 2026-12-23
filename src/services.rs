//! Everything that belongs to the open profile and is used from more than one
//! thread: CEF's UI and IO threads, the tokio runtime and Slint.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};

use anyhow::{Context, Result};

use crate::adblock::Adblock;
use crate::config::Config;
use crate::downloads::Downloads;
use crate::extensions::manager::Manager;
use crate::extensions::userscripts::Userscripts;
use crate::media::Media;
use crate::profiles::{Profile, Profiles};
use crate::sites::Sites;
use crate::storage::db::Database;
use crate::vault::Vault;
use crate::vault::auth::AuthGate;

pub struct Services {
    pub runtime: tokio::runtime::Runtime,
    pub profiles: Profiles,
    pub profile_id: String,
    pub dir: PathBuf,
    db: Mutex<Database>,
    config: RwLock<Arc<Config>>,
    pub adblock: Adblock,
    pub sites: Sites,
    pub vault: Vault,
    /// Asks who is at the keyboard before saved passwords are shown.
    pub gate: AuthGate,
    pub userscripts: Userscripts,
    pub extensions: Manager,
    pub downloads: Downloads,
    pub media: Media,
    /// Proves that a `prism://…/api/` call comes from a page Prism served.
    pub token: String,
}

static SERVICES: OnceLock<Services> = OnceLock::new();

pub const CONFIG_KEY: &str = "config";
const BLOCKED_KEY: &str = "blocked_total";

/// Open a profile's data. Once per process.
pub fn init(profiles: Profiles, profile: &Profile) -> Result<&'static Services> {
    let dir = profiles.dir(&profile.id);
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    if profile.id == crate::profiles::DEFAULT_ID
        && let Err(err) = crate::profiles::adopt_legacy_data(&crate::profiles::data_root(), &dir)
    {
        eprintln!("prism: data of an older version was not taken over: {err:#}");
    }
    let db = Database::open(&dir.join("prism.db"))?;
    let config = match db.setting(CONFIG_KEY)? {
        Some(json) => Config::from_json(&json),
        None => dirs::config_dir()
            .and_then(|d| std::fs::read_to_string(d.join("prism").join("config.toml")).ok())
            .filter(|_| profile.id == crate::profiles::DEFAULT_ID)
            .map(|text| Config::from_legacy_toml(&text))
            .unwrap_or_default(),
    };
    if let Err(err) = db.seed_default_pins() {
        eprintln!("prism: the default shortcuts were not added: {err:#}");
    }
    let blocked = db.setting(BLOCKED_KEY)?.and_then(|n| n.parse().ok()).unwrap_or(0);
    let services = Services {
        runtime: tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build()?,
        profile_id: profile.id.clone(),
        adblock: Adblock::new(dir.join("filters"), blocked),
        sites: Sites::load(&db),
        vault: Vault::new(&profile.id, &dir, &db),
        gate: AuthGate::default(),
        userscripts: Userscripts::load(&db, dir.join("userscripts"), &config),
        extensions: Manager::new(dir.join("extensions")),
        downloads: Downloads::new(config.downloads.max_active),
        media: Media::default(),
        token: crate::vault::random::<16>()?.iter().map(|b| format!("{b:02x}")).collect(),
        config: RwLock::new(Arc::new(config)),
        db: Mutex::new(db),
        profiles,
        dir,
    };
    if SERVICES.set(services).is_err() {
        anyhow::bail!("the profile is already open");
    }
    Ok(get())
}

pub fn try_get() -> Option<&'static Services> {
    SERVICES.get()
}

/// The open profile. Only used after [`init`].
pub fn get() -> &'static Services {
    SERVICES.get().expect("services are initialised before CEF and the UI start")
}

/// The profile's database. Hold the guard only for the query itself.
pub fn db() -> MutexGuard<'static, Database> {
    get().db.lock().unwrap_or_else(|e| e.into_inner())
}

impl Services {
    pub fn config(&self) -> Arc<Config> {
        self.config.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Replace the settings, save them and apply what can change at run time.
    pub fn set_config(&'static self, new: Config) -> Result<()> {
        let old = self.config();
        if *old == new {
            return Ok(());
        }
        db().set_setting(CONFIG_KEY, &new.to_json())?;
        let new = Arc::new(new);
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = new.clone();

        if old.privacy.lists != new.privacy.lists
            || old.privacy.custom_filters != new.privacy.custom_filters
            || old.privacy.reject_cookie_banners != new.privacy.reject_cookie_banners
        {
            let privacy = new.privacy.clone();
            self.runtime.spawn_blocking(move || {
                if let Err(err) = self.adblock.rebuild(&privacy) {
                    eprintln!("prism: the filter lists could not be rebuilt: {err:#}");
                }
            });
        }
        if old.privacy.block_third_party_cookies != new.privacy.block_third_party_cookies {
            self.sites.apply_global(&new);
        }
        if old.downloads.max_active != new.downloads.max_active {
            self.downloads.set_max_active(new.downloads.max_active);
        }
        if old.passwords.reauth_timeout != new.passwords.reauth_timeout {
            // A stricter choice counts at once.
            crate::app::passwords::lock();
        }
        if old.extensions != new.extensions {
            self.userscripts.rebuild(&new);
            crate::app::on_every_window(|app| app.refresh_user_content());
        }
        crate::app::on_every_window(move |app| app.config_changed(&old));
        Ok(())
    }

    pub fn update_config(&'static self, change: impl FnOnce(&mut Config)) {
        let mut config = (*self.config()).clone();
        change(&mut config);
        if let Err(err) = self.set_config(config) {
            crate::app::notify_error(format!("The setting could not be saved: {err:#}"));
        }
    }

    pub fn profile(&self) -> Profile {
        self.profiles.get(&self.profile_id).unwrap_or_else(|| self.profiles.last_used())
    }

    /// Remember the counter of blocked requests.
    pub fn save_counters(&self) {
        let _ = db().set_setting(BLOCKED_KEY, &self.adblock.total_blocked().to_string());
    }

    /// Background work that keeps the profile up to date.
    pub fn start_maintenance(&'static self) {
        self.runtime.spawn(async move {
            let build = move || {
                if let Err(err) = self.adblock.rebuild(&self.config().privacy) {
                    eprintln!("prism: ad blocking is off, the filter lists cannot be read: {err:#}");
                }
            };
            let _ = tokio::task::spawn_blocking(build).await;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                match self.adblock.update(false).await {
                    Ok(true) => drop(tokio::task::spawn_blocking(build).await),
                    Ok(false) => {}
                    Err(err) => eprintln!("prism: the filter lists were not updated: {err:#}"),
                }
                if self.config().extensions.auto_update {
                    self.extensions.update_all().await;
                }
                tokio::time::sleep(std::time::Duration::from_secs(6 * 3600)).await;
            }
        });
    }
}

/// Lower-case host name of an address ("" if it has none).
pub fn host_of(url: &str) -> String {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)).unwrap_or_default()
}
