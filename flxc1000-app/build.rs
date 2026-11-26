/*
 * SPDX-FileCopyrightText: 2026 Copyright (c) Contributors to the Eclipse Foundation
 *
 * See the NOTICE file(s) distributed with this work for additional
 * information regarding copyright ownership.
 *
 * This program and the accompanying materials are made available under the
 * terms of the Apache License Version 2.0 which is available at
 * https://www.apache.org/licenses/LICENSE-2.0
 *
 * SPDX-License-Identifier: Apache-2.0
 */

use std::{path::Path, process::Command};

fn main() {
    println!("cargo:rerun-if-env-changed=FLXC1000_VERSION");

    // Watch the Git metadata that affects the displayed version.
    for path in ["HEAD", "index", "packed-refs", "refs/tags"] {
        watch_git_path(path);
    }

    // Watch the current branch reference, if HEAD points to a branch.
    if let Some(branch) = git_output(&["symbolic-ref", "--quiet", "HEAD"]) {
        watch_git_path(&branch);
    }

    // Changes to any tracked repository file can affect the --dirty suffix
    watch_tracked_files();

    let version = std::env::var("FLXC1000_VERSION")
        .ok()
        .or_else(git_version)
        .unwrap_or_else(|| std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "unknown".into()));

    println!("cargo:rustc-env=FLXC1000_BUILD_VERSION={version}");
}

fn watch_git_path(path: &str) {
    if let Some(path) = git_output(&["rev-parse", "--path-format=absolute", "--git-path", path]) {
        println!("cargo:rerun-if-changed={path}");
    }
}

fn watch_tracked_files() {
    let Some(root) = git_output(&["rev-parse", "--show-toplevel"]) else {
        return;
    };

    let Some(files) = git_output(&["-C", &root, "ls-files", "-z"]) else {
        return;
    };

    for file in files.split('\0').filter(|file| !file.is_empty()) {
        let path = Path::new(&root).join(file);

        println!("cargo:rerun-if-changed={}", path.display());
    }
}

fn git_output(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;

    if !output.status.success() {
        return None;
    }

    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn git_version() -> Option<String> {
    git_output(&["describe", "--tags", "--always", "--dirty"])
}
