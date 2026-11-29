pub(crate) mod private_file;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use ed25519_dalek::SigningKey;
use serde::{Deserialize, Deserializer, Serialize};
use teravars::{Engine, discover_config_files, load_merged, system_context};

use crate::protocol::{PortableTrip, Room, valid_handle};
use crate::scope::Scope;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Language {
    #[default]
    En,
    Ja,
}

impl Language {
    pub(crate) fn text<'a>(self, en: &'a str, ja: &'a str) -> &'a str {
        match self {
            Self::En => en,
            Self::Ja => ja,
        }
    }

    pub(crate) fn localize(self, error: anyhow::Error) -> anyhow::Error {
        match error.downcast_ref::<crate::protocol::Validation>() {
            Some(validation) => anyhow::anyhow!(validation.text(self == Self::Ja)),
            None => error,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Veranda {
    name: String,
    key: String,
}

impl Veranda {
    fn validate_name(name: &str) -> Result<()> {
        ensure!(
            crate::scope::valid_veranda_name(name),
            "veranda name must be 1–96 UTF-8 bytes without control characters, template tags or surrounding whitespace"
        );
        Ok(())
    }

    pub(crate) fn into_scope(self) -> Result<(Scope, String)> {
        Self::validate_name(&self.name)?;
        Ok((
            Scope::from_key_hex(&self.key).map_err(|e| Language::En.localize(e))?,
            self.name,
        ))
    }

    pub(crate) fn generate(name: String) -> Result<String> {
        Self::validate_name(&name)?;
        let mut key = [0u8; 32];
        getrandom::fill(&mut key)?;
        #[derive(Serialize)]
        struct Snippet {
            veranda: Veranda,
        }
        Ok(toml::to_string(&Snippet {
            veranda: Veranda {
                name,
                key: hex::encode(key),
            },
        })?)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IdentityConfig {
    name: String,
    #[serde(default)]
    trip: bool,
    trip_file: Option<PathBuf>,
}

pub(crate) struct Identity {
    pub name: String,
    pub profile_trip: bool,
    pub portable_key: Option<SigningKey>,
}

impl IdentityConfig {
    pub(crate) fn resolve(self, scope: &Scope) -> Result<Identity> {
        let portable_key = match self.trip_file {
            Some(path) => {
                let text = std::fs::read_to_string(path).context("reading identity.trip_file")?;
                let portable = PortableTrip::parse(&text)
                    .map_err(|_| anyhow::anyhow!("invalid recovery code in identity.trip_file"))?;
                Some(portable.signing_key(scope))
            }
            None => None,
        };
        Ok(Identity {
            name: self.name,
            profile_trip: self.trip && portable_key.is_none(),
            portable_key,
        })
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    pub language: Language,
    pub auto_update: bool,
    pub data_dir: Option<PathBuf>,
    pub invite_base: String,
    pub veranda: Option<Veranda>,
    pub identity: Option<IdentityConfig>,
    pub history: crate::history::History,
    #[serde(deserialize_with = "favorites")]
    pub favorites: Vec<Room>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            language: Language::default(),
            auto_update: true,
            data_dir: None,
            invite_base: "https://yukimemi.github.io/engawa/".into(),
            veranda: None,
            identity: None,
            history: Default::default(),
            favorites: Vec::new(),
        }
    }
}

fn favorites<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<Room>, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Favorite {
        name: String,
        history: bool,
    }

    Vec::<Favorite>::deserialize(input)?
        .into_iter()
        .map(|f| Room::new(&f.name, f.history).map_err(serde::de::Error::custom))
        .collect()
}

impl Config {
    pub(crate) fn load(explicit: Option<&Path>) -> Result<Self> {
        if let Some(path) = explicit {
            let path = std::path::absolute(path)?;
            if path.is_dir() {
                return Self::directory(&path);
            }
            return Self::read(
                path.parent().context("invalid config path")?,
                std::slice::from_ref(&path),
            );
        }
        let root = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .or_else(dirs::config_dir);
        if let Some(dir) = root.map(|dir| dir.join("engawa"))
            && dir
                .try_exists()
                .with_context(|| format!("checking {}", dir.display()))?
        {
            return Self::directory(&dir);
        }
        Ok(Self::default())
    }

    fn directory(dir: &Path) -> Result<Self> {
        Self::read(dir, &discover_config_files(dir)?)
    }

    fn read(base: &Path, files: &[PathBuf]) -> Result<Self> {
        if files.is_empty() {
            return Ok(Self::default());
        }
        // Parser and template diagnostics can quote the line containing a bearer key.
        let mut table = load_merged(files, &mut Engine::default(), &system_context())
            .map_err(|_| {
                anyhow::anyhow!(
                    "could not load Engawa config in {} (check TOML, includes and templates)",
                    base.display()
                )
            })?
            .config;
        table.remove("vars");
        let mut cfg: Self = toml::Value::Table(table).try_into().map_err(|_| {
            anyhow::anyhow!(
                "invalid Engawa configuration fields or values in {}",
                base.display()
            )
        })?;
        ensure!(
            cfg.history.valid(),
            "history.days must be 7–365 and history.posts must be 200–5000"
        );
        if let Some(identity) = &mut cfg.identity {
            ensure!(
                valid_handle(&identity.name),
                "invalid identity.name: use 1–48 UTF-8 bytes without surrounding whitespace, controls or a trip marker"
            );
            if let Some(path) = &mut identity.trip_file {
                ensure!(identity.trip, "identity.trip_file requires trip = true");
                ensure!(!path.as_os_str().is_empty(), "identity.trip_file is empty");
                if path.is_relative() {
                    *path = base.join(&*path);
                }
            }
        }
        if let Some(dir) = &mut cfg.data_dir {
            ensure!(
                !dir.as_os_str().is_empty(),
                "configured data_dir cannot be empty"
            );
            if dir.is_relative() {
                *dir = base.join(&*dir);
            }
        }
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_defaults_to_english_and_requires_a_supported_code() -> Result<()> {
        assert_eq!(Config::default().language, Language::En);
        for (value, expected) in [("en", Language::En), ("ja", Language::Ja)] {
            let cfg: Config = toml::from_str(&format!("language = '{value}'"))?;
            assert_eq!(cfg.language, expected);
        }
        assert!(toml::from_str::<Config>("language = 'jp'").is_err());
        Ok(())
    }

    #[test]
    fn includes_templates_and_overlays_use_consistent_room_identity() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        std::fs::write(dir.join("common.toml"), "[vars]\nroom = '縁側'\n")?;
        std::fs::write(
            dir.join("config.toml"),
            "include = ['common.toml']\ndata_dir = 'old'\n[[favorites]]\nname = '{{ vars.room }}'\nhistory = true\n",
        )?;
        std::fs::write(
            dir.join("config.local.toml"),
            "data_dir = 'local'\nauto_update = false\n",
        )?;
        let cfg = Config::load(Some(dir))?;
        assert_eq!(cfg.data_dir.unwrap(), dir.join("local"));
        assert!(!cfg.auto_update);
        assert_eq!(cfg.favorites[0].id, Room::new("縁側", true)?.id);
        let base = Config::load(Some(&dir.join("config.toml")))?;
        assert_eq!(base.data_dir.unwrap(), dir.join("old"));
        assert!(base.auto_update);
        Ok(())
    }

    #[test]
    fn history_limits_are_local_and_bounded() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        for (settings, days, posts) in [
            ("", 7, 200),
            ("days=30", 30, 200),
            ("posts=1000", 7, 1000),
            ("days=365\nposts=5000", 365, 5000),
        ] {
            std::fs::write(&path, format!("[history]\n{settings}"))?;
            let history = Config::load(Some(&path))?.history;
            assert_eq!((history.days, history.posts), (days, posts));
        }
        for invalid in [
            "days=6",
            "days=366",
            "posts=199",
            "posts=5001",
            "days=7.5",
            "posts=-1",
            "day=8",
        ] {
            std::fs::write(&path, format!("[history]\n{invalid}"))?;
            assert!(Config::load(Some(&path)).is_err());
        }
        Ok(())
    }

    #[test]
    fn identity_requires_a_valid_name_and_opts_in_to_trip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(Config::load(Some(dir.path()))?.identity.is_none());
        let path = dir.path().join("config.toml");
        for (settings, trip) in [("", false), ("trip = true", true)] {
            std::fs::write(&path, format!("[identity]\nname = 'ゆき'\n{settings}"))?;
            let identity = Config::load(Some(&path))?.identity.unwrap();
            assert_eq!(identity.name, "ゆき");
            assert_eq!(identity.trip, trip);
        }
        for settings in [
            "trip = true",
            "name = ''",
            "name = ' ゆき'",
            "name = '◆1234'",
            "name = 'ゆき'\ntrip_file = 'missing'",
            "name = 'ゆき'\ntrip = false\ntrip_file = 'missing'",
            "name = 'ゆき'\ntrip = true\ntrip_file = ''",
        ] {
            std::fs::write(&path, format!("[identity]\n{settings}"))?;
            assert!(Config::load(Some(&path)).is_err());
        }
        Ok(())
    }

    #[test]
    fn portable_trip_resolves_relative_to_config_and_rejects_bad_files_privately() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("config.toml");
        let file = dir.path().join("recovery.trip");
        std::fs::write(
            &config,
            "[identity]\nname = 'ゆき'\ntrip = true\ntrip_file = 'recovery.trip'\n",
        )?;
        let load = |source: &Path| Config::load(Some(source))?.identity.context("no identity");
        // Loading settings never depends on the recovery file existing.
        assert!(load(&config)?.resolve(&Scope::Public).is_err());
        let invalid = "not-a-valid-private-recovery-code";
        std::fs::write(&file, invalid)?;
        let err = load(&config)?.resolve(&Scope::Public).err().unwrap();
        assert!(!format!("{err:#}").contains(invalid));
        let trip = PortableTrip::generate()?;
        std::fs::write(file, format!("{}\r\n", trip.phrase()))?;
        for source in [dir.path(), &config] {
            let resolved = load(source)?.resolve(&Scope::Public)?;
            assert!(!resolved.profile_trip);
            assert_eq!(
                resolved.portable_key.unwrap().verifying_key(),
                trip.signing_key(&Scope::Public).verifying_key()
            );
        }
        Ok(())
    }
}
