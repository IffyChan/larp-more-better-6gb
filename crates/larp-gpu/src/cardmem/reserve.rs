//! The card's memory asked of Windows as the least the game needs
//! (`LARP_CARD_RESERVE`).
//!
//! When the programs on a PC want more of the card's memory than there is,
//! Windows moves some of it to the PC's memory, and frames are slow while the
//! card reads it from there. `IDXGIAdapter3::SetVideoMemoryReservation` names
//! what a program cannot do without; Windows takes it as a hint for whose
//! memory to leave in place. It raises no budget. A layer that names nothing
//! has no such floor.
//!
//! What is asked is what Windows offers (`AvailableForReservation`), in
//! players' logs about half the card: 3.7 GB of 8, less than the world uses
//! there. Asked once, right before the swap chain is made.
//!
//! The idea of naming a floor for small cards is from clancy-larp 1.10
//! (GPL-3.0-or-later, its release notes); the code is written here.

use std::ffi::OsStr;

/// The cards the floor is asked for by itself: from 3 GB (below it are mostly
/// processors' own graphics, whose memory is the PC's) through the 12 GB ones.
const LEAST_CARD: u64 = 3 << 30;
const MOST_CARD: u64 = 25 << 29;

/// What `LARP_CARD_RESERVE` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ask {
    /// Unset: all that is offered, on cards of 3 to 12 GB.
    Auto,
    Off,
    /// All that is offered, on any card.
    On,
    /// This many bytes at most, on any card.
    Bytes(u64),
}

pub(crate) fn parse(value: Option<&OsStr>) -> Ask {
    let Some(value) = value else { return Ask::Auto };
    let word = value.to_string_lossy().trim().to_ascii_lowercase();
    match word.as_str() {
        "" => Ask::Auto,
        "0" | "off" | "false" | "no" => Ask::Off,
        "1" | "on" | "true" | "yes" => Ask::On,
        _ => match word.parse::<u64>().ok().and_then(|mb| mb.checked_mul(1 << 20)) {
            Some(bytes) => Ask::Bytes(bytes),
            None => {
                tracing::warn!(value = %word, "card memory: LARP_CARD_RESERVE is neither on, off nor whole MB; left at its default");
                Ask::Auto
            }
        },
    }
}

/// The bytes to reserve on a card of `dedicated` bytes where Windows offers
/// `offered`; `limit` is the launch's own lower budget (0: none), which the
/// floor never passes.
pub(crate) fn amount(ask: Ask, dedicated: u64, offered: u64, limit: u64) -> u64 {
    let wanted = match ask {
        Ask::Off => 0,
        Ask::Auto if !(LEAST_CARD..=MOST_CARD).contains(&dedicated) => 0,
        Ask::Auto | Ask::On => offered,
        Ask::Bytes(bytes) => bytes.min(offered),
    };
    if limit == 0 { wanted } else { wanted.min(limit) }
}

/// Asks for the floor through `set` and says in the log what came of it.
/// Returns the bytes Windows took, 0 where nothing was asked or it refused.
pub(crate) fn ask_for<E: std::fmt::Display>(bytes: u64, set: impl FnOnce(u64) -> Result<(), E>) -> u64 {
    if bytes == 0 {
        return 0;
    }
    match set(bytes) {
        Ok(()) => {
            tracing::info!("card memory: asked Windows to hold {} MB of the card for the game (LARP_CARD_RESERVE)", bytes >> 20);
            bytes
        }
        Err(e) => {
            tracing::warn!(error = %e, "card memory: Windows did not take the reservation of {} MB; the game runs without it", bytes >> 20);
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;
    const MB: u64 = 1 << 20;

    fn said(word: &str) -> Ask {
        parse(Some(OsStr::new(word)))
    }

    #[test]
    fn the_switch_is_read_as_words_or_megabytes() {
        assert_eq!(parse(None), Ask::Auto);
        for off in ["0", "off", "FALSE", " no "] {
            assert_eq!(said(off), Ask::Off, "{off}");
        }
        for on in ["1", "on", "True", "yes"] {
            assert_eq!(said(on), Ask::On, "{on}");
        }
        assert_eq!(said("3000"), Ask::Bytes(3000 * MB));
        for odd in ["", "3 GB", "-5", "18446744073709551615"] {
            assert_eq!(said(odd), Ask::Auto, "{odd}");
        }
    }

    #[test]
    fn small_cards_are_asked_for_by_default_and_large_ones_only_when_told() {
        assert_eq!(amount(Ask::Auto, 7957 * MB, 3718 * MB, 0), 3718 * MB);
        assert_eq!(amount(Ask::Auto, 5996 * MB, 2800 * MB, 0), 2800 * MB);
        assert_eq!(amount(Ask::Auto, 12282 * MB, 5865 * MB, 0), 5865 * MB);
        for other in [512 * MB, 2 * GB, 16 * GB, 24 * GB] {
            assert_eq!(amount(Ask::Auto, other, 4 * GB, 0), 0, "{} MB", other >> 20);
            assert_eq!(amount(Ask::On, other, 4 * GB, 0), 4 * GB);
        }
        assert_eq!(amount(Ask::Off, 8 * GB, 4 * GB, 0), 0);
    }

    #[test]
    fn never_more_than_offered_nor_past_the_launchs_own_budget() {
        assert_eq!(amount(Ask::Bytes(6 * GB), 8 * GB, 3718 * MB, 0), 3718 * MB);
        assert_eq!(amount(Ask::Bytes(2 * GB), 24 * GB, 11 * GB, 0), 2 * GB);
        assert_eq!(amount(Ask::Auto, 8 * GB, 4 * GB, 3 * GB), 3 * GB);
        assert_eq!(amount(Ask::Auto, 8 * GB, 0, 0), 0);
    }

    #[test]
    fn a_refusal_leaves_the_game_running_without_it() {
        assert_eq!(ask_for(0, |_| -> Result<(), &str> { panic!("nothing is asked for 0 bytes") }), 0);
        assert_eq!(ask_for(GB, |b| if b == GB { Ok(()) } else { Err("other bytes") }), GB);
        assert_eq!(ask_for(GB, |_| Err("refused")), 0);
    }
}
