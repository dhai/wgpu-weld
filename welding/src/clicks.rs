// Copyright 2026 Mark Alan Boykin
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
// SPDX-License-Identifier: MPL-2.0

//! Click counting for windowless browsers. In offscreen mode CEF takes the
//! click count from the embedder (`send_mouse_click_event`'s
//! `click_count`): Chromium makes `dblclick`, `event.detail` and word or
//! line selection from it, and makes none of them from a count that is
//! always 1. A press counts on from the last one when it is the same
//! button, soon enough and close enough; its release carries the same
//! count, as a window system's would.

use std::time::{Duration, Instant};

use crate::surface::MouseButton;

/// How soon a press must follow the last to count on (the common system
/// default; Windows' and GTK's settings start at 500 ms).
pub const DOUBLE_CLICK_TIME: Duration = Duration::from_millis(500);

/// How far a press may land from the last, in DIP, and still count on.
pub const DOUBLE_CLICK_DISTANCE: i32 = 4;

#[derive(Clone, Copy, Debug)]
struct Press {
    at: Instant,
    x: i32,
    y: i32,
    button: MouseButton,
    count: i32,
}

/// One view's clicks: the last press, and the count it made.
#[derive(Debug, Default)]
pub struct Clicks {
    last: Option<Press>,
}

impl Clicks {
    /// A press at `(x, y)` (DIP) at `at`: its count (1 for a first click).
    pub fn press(&mut self, button: MouseButton, x: i32, y: i32, at: Instant) -> i32 {
        let count = match self.last {
            Some(p)
                if p.button == button
                    && at.saturating_duration_since(p.at) <= DOUBLE_CLICK_TIME
                    && (x - p.x).abs() <= DOUBLE_CLICK_DISTANCE
                    && (y - p.y).abs() <= DOUBLE_CLICK_DISTANCE =>
            {
                p.count + 1
            },
            _ => 1,
        };
        self.last = Some(Press {
            at,
            x,
            y,
            button,
            count,
        });
        count
    }

    /// A release of `button`: the count of the press it ends (1 when there
    /// was none, or another button was pressed since).
    pub fn release(&self, button: MouseButton) -> i32 {
        self.last
            .filter(|p| p.button == button)
            .map_or(1, |p| p.count)
    }

    /// The pointer left the view: the next press starts over.
    pub fn reset(&mut self) {
        self.last = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presses_count_on_when_soon_close_and_the_same_button() {
        let mut c = Clicks::default();
        let t = Instant::now();
        assert_eq!(c.press(MouseButton::Left, 10, 10, t), 1);
        assert_eq!(c.release(MouseButton::Left), 1);
        assert_eq!(
            c.press(MouseButton::Left, 12, 9, t + Duration::from_millis(200)),
            2
        );
        assert_eq!(c.release(MouseButton::Left), 2);
        assert_eq!(
            c.press(MouseButton::Left, 12, 9, t + Duration::from_millis(400)),
            3,
            "a triple click"
        );
        // too late, too far, another button: a first click again
        assert_eq!(
            c.press(MouseButton::Left, 12, 9, t + Duration::from_millis(1000)),
            1
        );
        assert_eq!(
            c.press(MouseButton::Left, 30, 9, t + Duration::from_millis(1100)),
            1
        );
        assert_eq!(
            c.press(MouseButton::Right, 30, 9, t + Duration::from_millis(1200)),
            1
        );
        assert_eq!(
            c.release(MouseButton::Left),
            1,
            "the last press was another button's"
        );
        // left the view: starts over
        assert_eq!(
            c.press(MouseButton::Right, 30, 9, t + Duration::from_millis(1300)),
            2
        );
        c.reset();
        assert_eq!(
            c.press(MouseButton::Right, 30, 9, t + Duration::from_millis(1400)),
            1
        );
    }
}
