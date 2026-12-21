// SPDX-License-Identifier: AGPL-3.0-only
//! Boot-banner art (the Goosethropic goose, WARI, "by GOOSETHROPIC") as pure data.
//!
//! Pure ASCII, one string per line, no escapes, so it renders on any 8N1
//! terminal and survives CR/LF translation. Whoever changes the art keeps
//! the guard below true: the build fails, not the UART, if a line is
//! non-ASCII or wider than a classic 80-column terminal.
//!
//! Cost: about 1 KB of rodata and ~92 ms of UART time at 115 200 baud
//! (1 055 bytes x 10 bits / 115 200), once per boot.

/// Widest line a classic serial terminal shows without wrapping.
pub const BANNER_MAX_COLS: usize = 80;

/// Number of lines in [`BANNER_ART`].
pub const BANNER_LINES: usize = 29;

/// The banner, top to bottom. An empty string is a blank line.
pub const BANNER_ART: [&str; BANNER_LINES] = [
    "                  @@@",
    "@@@               @@@@",
    "@@@@@@@           @@@@@@",
    "@@@@ @@@@@@       @@@@@@@@",
    " @@@@@@@@@@@@@     @@  @@@@@",
    "  @@@  @@@@@@@@@@   @@@@@@@@",
    "   @@@@@@@@ @@@@@@@@@@@@@ @@@            @@@@@@@",
    "    @@@@@@@@@@@@@@@@@@    @@@         @@@@@@@@@@@@@@@",
    "       @@@@ @@ @@@@@@@@@  @ @@     @@@@@@@@@@@@@@@@",
    "          @@@@@@@@  @@ @@@@@@@@@@@@@@@@@@@@@@@@@@@@",
    "           @@ @@ @   @@@ @@@@@@@@@@ @@@@@@",
    "            @@@@ @@   @@@@@@  @@@@@@@",
    "              @@@@@@@@@@@@@@@@@@@@@@",
    "               @@@@@    @@@@@@@@@@@",
    "        @@@@@@@@@@ @@@@@@@@@  @@@",
    "        @@@@@@@@@@@@@@@ @@@@@@@",
    "            @@@@@@@@@@@@@@@@",
    "           @@@@@@@@@@@@@@",
    "             @@@@@",
    "",
    "     @@     @@     @@@@@     @@@@@@@     @@@@@@",
    "     @@     @@    @@   @@    @@    @@      @@",
    "     @@  @  @@   @@     @@   @@    @@      @@",
    "     @@ @@@ @@   @@@@@@@@@   @@@@@@@       @@",
    "     @@@@ @@@@   @@     @@   @@   @@       @@",
    "     @@@   @@@   @@     @@   @@    @@      @@",
    "     @@     @@   @@     @@   @@     @@   @@@@@@",
    "",
    "            b y   G O O S E T H R O P I C",
];

// Compile-time guard (no runtime assert on the boot path; a bad banner fails
// the build, not the UART): every byte is printable ASCII and every line
// fits BANNER_MAX_COLS.
const _: () = {
    let mut i = 0;
    while i < BANNER_ART.len() {
        let line = BANNER_ART[i].as_bytes();
        assert!(line.len() <= BANNER_MAX_COLS, "banner line too wide");
        let mut j = 0;
        while j < line.len() {
            assert!(line[j] >= 0x20 && line[j] < 0x7f, "banner is not printable ASCII");
            j += 1;
        }
        i += 1;
    }
};
