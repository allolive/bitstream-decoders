// SPDX-License-Identifier: LGPL-3.0-or-later
//! The E-AC-3 decoder on files: `eac3-tool info|decode|validate|bench` (`eac3::cli`).

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(bitstream_decoders::eac3::cli::main(&args));
}
