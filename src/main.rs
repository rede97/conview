// SPDX-License-Identifier: GPL-3.0-or-later
#![windows_subsystem = "windows"]

fn main() -> std::process::ExitCode {
    conview::client(conview::DirectHost::Adjacent)
}
