//! Bounded room subscriptions, independent of the currently viewed room.
use std::collections::BTreeSet;

pub(crate) const BACKGROUND_LIMIT: usize = 15;
pub(crate) const SLICE_MS: i64 = 30_000;
const RENDEZVOUS_MS: i64 = 10_000;

#[derive(Debug, Default)]
pub(crate) struct Rotation {
    cursor: Option<String>,
    next: Option<i64>,
    hot: Option<String>,
    hot_until: i64,
    pending: Option<String>,
}

impl Rotation {
    /// Keep a slice long enough to exchange history, rotate ordinary slots fairly, and
    /// reserve a rendezvous slot for a fresh notice even when the ordinary slots are full.
    pub(crate) fn select<'a>(
        &mut self,
        now: i64,
        candidates: impl IntoIterator<Item = &'a str>,
        current: Option<&str>,
        active: impl IntoIterator<Item = &'a str>,
        priority: Option<&str>,
    ) -> Vec<String> {
        let candidates: BTreeSet<_> = candidates
            .into_iter()
            .filter(|id| Some(*id) != current)
            .collect();
        let rotate = self.next.is_none_or(|next| now >= next);
        if rotate {
            self.next = Some(now.saturating_add(SLICE_MS));
        }
        if now >= self.hot_until
            || self
                .hot
                .as_deref()
                .is_some_and(|id| !candidates.contains(id))
        {
            self.hot = None;
        }
        if self
            .pending
            .as_deref()
            .is_some_and(|id| !candidates.contains(id))
        {
            self.pending = None;
        }
        let priority = priority.filter(|id| candidates.contains(id));
        if self.hot.is_none() {
            self.hot = self.pending.take().or_else(|| priority.map(str::to_owned));
            self.hot_until = now.saturating_add(RENDEZVOUS_MS);
        } else if self.pending.is_none() && priority != self.hot.as_deref() {
            self.pending = priority.map(str::to_owned);
        }
        let hot = self.hot.as_deref();
        let limit = BACKGROUND_LIMIT - usize::from(hot.is_some());
        let mut selected: BTreeSet<_> = if rotate {
            BTreeSet::new()
        } else {
            active
                .into_iter()
                .filter(|id| Some(*id) != hot && candidates.contains(id))
                .take(limit)
                .collect()
        };
        let cursor = self.cursor.as_deref();
        let mut last = None;
        for &id in candidates
            .iter()
            .filter(|&&id| cursor.is_none_or(|c| id > c))
            .chain(
                candidates
                    .iter()
                    .filter(|&&id| cursor.is_some_and(|c| id <= c)),
            )
        {
            if selected.len() == limit {
                break;
            }
            if Some(id) != hot && selected.insert(id) {
                last = Some(id);
            }
        }
        if let Some(last) = last {
            self.cursor = Some(last.to_owned());
        }
        if let Some(hot) = hot {
            selected.insert(hot);
        }
        selected.into_iter().map(str::to_owned).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_reaches_all_rooms_and_rendezvous_is_immediate_and_stable() {
        let rooms: Vec<_> = (0..80).map(|i| format!("{i:02}")).collect();
        let candidates = || rooms.iter().map(String::as_str);
        let mut scheduler = Rotation::default();
        let mut active = scheduler.select(0, candidates(), Some("00"), [], None);
        assert_eq!(active.len(), BACKGROUND_LIMIT);
        assert!(!active.iter().any(|id| id == "00"));
        active = scheduler.select(
            1,
            candidates(),
            Some("00"),
            active.iter().map(String::as_str),
            Some("79"),
        );
        assert!(active.iter().any(|id| id == "79"));
        assert_eq!(active.len(), BACKGROUND_LIMIT);
        let stable = scheduler.select(
            2,
            candidates(),
            Some("00"),
            active.iter().map(String::as_str),
            Some("78"),
        );
        assert_eq!(stable, active);
        let rendezvous = scheduler.select(
            RENDEZVOUS_MS + 1,
            candidates(),
            Some("00"),
            active.iter().map(String::as_str),
            None,
        );
        assert!(rendezvous.iter().any(|id| id == "78"));
        active = rendezvous;
        let mut visited: BTreeSet<_> = active.iter().cloned().collect();
        for i in 1..=7 {
            active = scheduler.select(
                i * SLICE_MS,
                candidates(),
                Some("00"),
                active.iter().map(String::as_str),
                Some("79"),
            );
            assert_eq!(active.len(), BACKGROUND_LIMIT);
            visited.extend(active.iter().cloned());
        }
        assert_eq!(visited.len(), rooms.len() - 1);
    }
}
