use serde::{Deserialize, Serialize};

use crate::protocol::{POSTS, WEEK};

/// This device's archive for retained rooms, never the size of the wire window.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct History {
    pub days: i64,
    pub posts: usize,
}

impl Default for History {
    fn default() -> Self {
        Self {
            days: 7,
            posts: POSTS,
        }
    }
}

impl History {
    pub fn valid(self) -> bool {
        (7..=365).contains(&self.days) && (POSTS..=5000).contains(&self.posts)
    }

    pub fn age_ms(self) -> i64 {
        self.days * (WEEK / 7)
    }
}

pub(crate) const LIVE_ROOMS: usize = 16;
