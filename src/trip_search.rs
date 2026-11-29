use std::{
    io::{IsTerminal, Write},
    num::NonZeroU64,
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use clap::Args;

use crate::{
    protocol::{PortableTrip, TRIP_ALPHABET, trip_mark},
    scope::Scope,
    write_trip_file,
};

#[derive(Args)]
pub(crate) struct Find {
    /// Match anywhere in the 16-character mark (a-z, 2-7; case-insensitive).
    #[arg(value_parser = parse_pattern)]
    pattern: String,
    /// Number of matching keys to save.
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u16).range(1..))]
    count: u16,
    /// Directory for new private <mark>.trip files. Existing files are never overwritten.
    #[arg(long)]
    out_dir: PathBuf,
    /// Stop after this many keys, keeping partial results. By default, run until done or interrupted.
    #[arg(long)]
    max_attempts: Option<NonZeroU64>,
}

fn parse_pattern(text: &str) -> Result<String, String> {
    if !(1..=16).contains(&text.len())
        || !text
            .bytes()
            .all(|b| TRIP_ALPHABET.contains(&b.to_ascii_lowercase()))
    {
        return Err("use 1–16 Base32 characters: a–z or 2–7".into());
    }
    Ok(text.to_ascii_lowercase())
}

impl Find {
    pub(crate) fn run(self, scope: &Scope, mut out: impl Write) -> Result<()> {
        std::fs::create_dir_all(&self.out_dir)
            .with_context(|| format!("creating {}", self.out_dir.display()))?;
        let limit = self.max_attempts.map_or(u64::MAX, NonZeroU64::get);
        let interactive = std::io::stderr().is_terminal();
        let mut progress = Instant::now();
        let mut found = 0;
        for attempt in 1..=limit {
            let trip = PortableTrip::generate()?;
            if self.save_if_matching(&trip, scope, &mut out)? {
                found += 1;
                if found == self.count {
                    return Ok(());
                }
            }
            if interactive && attempt % 4096 == 0 && progress.elapsed() >= Duration::from_secs(3) {
                eprintln!("Searched {attempt} keys; saved {found}/{}", self.count);
                progress = Instant::now();
            }
        }
        bail!(
            "Search limit reached after {limit} attempts; saved {found}/{} candidates",
            self.count
        )
    }

    fn save_if_matching(
        &self,
        trip: &PortableTrip,
        scope: &Scope,
        out: &mut impl Write,
    ) -> Result<bool> {
        let key = trip.signing_key(scope);
        let mut hex = [0; 64];
        hex::encode_to_slice(key.verifying_key().as_bytes(), &mut hex).expect("32-byte public key");
        let mark = trip_mark(&hex);
        let mark = str::from_utf8(&mark).expect("Base32 is ASCII");
        if !mark.contains(&self.pattern) {
            return Ok(false);
        }
        let path = self.out_dir.join(format!("{mark}.trip"));
        write_trip_file(&path, trip)?;
        writeln!(out, "◆{mark}\t{}", path.display())?;
        out.flush()?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trip_search_uses_the_mark_peers_display_and_only_saves_matches() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let find = Find {
            pattern: parse_pattern("KWN").unwrap(),
            count: 1,
            out_dir: dir.path().into(),
            max_attempts: None,
        };
        let trip = PortableTrip::parse(concat!(
            "engawa-trip-v1-000102030405060708090a0b0c0d0e0f",
            "101112131415161718191a1b1c1d1e1f79c9f53d"
        ))?;
        let mut output = Vec::new();
        assert!(!find.save_if_matching(
            &trip,
            &Scope::from_key_hex(&"ab".repeat(32))?,
            &mut output
        )?);
        assert!(output.is_empty() && dir.path().read_dir()?.next().is_none());
        assert!(find.save_if_matching(&trip, &Scope::Public, &mut output)?);
        let mark = "shfo3kwnonmaoxy2";
        let path = dir.path().join(format!("{mark}.trip"));
        let line = String::from_utf8(output)?;
        assert_eq!(line.trim_end(), format!("◆{mark}\t{}", path.display()));
        let imported = PortableTrip::parse(&std::fs::read_to_string(path)?)?;
        let key = imported.signing_key(&Scope::Public);
        let post = crate::protocol::Record::named(
            &ed25519_dalek::SigningKey::from_bytes(&[7; 32]),
            "room",
            1,
            "test",
            "actor",
            Some(&key),
        )?;
        assert_eq!(post.display_author(), Some(format!("actor ◆{mark}")));
        assert!(
            find.save_if_matching(&trip, &Scope::Public, &mut Vec::new())
                .is_err()
        );
        for bad in ["", "012", "yuki!", "雪", "abcdefghijklmnopq"] {
            assert!(parse_pattern(bad).is_err());
        }
        Ok(())
    }
}
