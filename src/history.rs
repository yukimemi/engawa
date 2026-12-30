use serde::{Deserialize, Serialize};

use crate::protocol::{DAY, POSTS, WINDOW};

/// This device's archive for retained rooms. Peers exchange the part within the wire window.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct History {
    pub days: i64,
    pub posts: usize,
}

impl Default for History {
    fn default() -> Self {
        Self {
            days: WINDOW / DAY,
            posts: POSTS,
        }
    }
}

impl History {
    pub fn valid(self) -> bool {
        (7..=365).contains(&self.days) && (200..=5000).contains(&self.posts)
    }

    pub fn age_ms(self) -> i64 {
        self.days * DAY
    }

    /// Age limit for exchanging records: the wire window, or a shorter local archive.
    pub fn sync_ms(self) -> i64 {
        self.age_ms().min(WINDOW)
    }

    pub fn sync_posts(self) -> usize {
        self.posts.min(POSTS)
    }
}

pub(crate) const LIVE_ROOMS: usize = 16;
