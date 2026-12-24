//! Links between tape and chart panes of the same link group.

use super::{Dashboard, Message, pane};
use crate::widget::toast::Toast;
use crate::window;
use exchange::{InstrumentId, UnixMs, unit::Price};
use iced::{Task, widget::pane_grid};

impl Dashboard {
    fn linked_panes(
        &self,
        main_window: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
    ) -> Vec<(window::Id, pane_grid::Pane)> {
        let Some(group) = self
            .get_pane(main_window, window, pane)
            .and_then(|state| state.link_group)
        else {
            return Vec::new();
        };
        self.iter_all_panes(main_window)
            .filter(|(_, _, state)| state.link_group == Some(group))
            .map(|(window, pane, _)| (window, pane))
            .collect()
    }

    /// Moves linked charts of the print's instrument to it.
    pub(super) fn jump_linked_charts(
        &mut self,
        main_window: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
        instrument: InstrumentId,
        time: UnixMs,
        price: Price,
    ) -> Task<Message> {
        let mut unloaded = false;
        for (window, pane) in self.linked_panes(main_window, window, pane) {
            if let Some(state) = self.get_mut_pane(main_window, window, pane)
                && let pane::Content::Kline {
                    chart: Some(chart), ..
                } = &mut state.content
                && chart.carries_instrument(instrument)
            {
                unloaded |= !chart.jump_to_print(instrument, time, price);
            }
        }

        if unloaded {
            Task::done(Message::Notification(Toast::warn(
                "That bar is not loaded on the linked chart",
            )))
        } else {
            Task::none()
        }
    }

    /// Scrolls linked tapes of the instrument to `time`.
    pub(super) fn scroll_linked_tapes(
        &mut self,
        main_window: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
        instrument: InstrumentId,
        time: UnixMs,
    ) -> Task<Message> {
        let mut missing = false;
        for (window, pane) in self.linked_panes(main_window, window, pane) {
            if let Some(state) = self.get_mut_pane(main_window, window, pane)
                && let pane::Content::TimeAndSales(Some(panel)) = &mut state.content
                && panel.carries_instrument(instrument)
            {
                missing |= !panel.scroll_to_time(instrument, time);
            }
        }

        if missing {
            Task::done(Message::Notification(Toast::warn(
                "The tape no longer holds prints that old",
            )))
        } else {
            Task::none()
        }
    }
}
