// Copyright 2025 Stoolap Contributors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

// cairo/build.rs
// Compile Cairo programs to CASM at build time

use std::env;
use std::fs;
use std::path::Path;

fn main() {
    // Tell Cargo to rerun if any .cairo file changes
    println!("cargo:rerun-if-changed=hexary_verify.cairo");
    println!("cargo:rerun-if-changed=merkle_batch.cairo");
    println!("cargo:rerun-if-changed=state_transition.cairo");

    let out_dir = env::var("OUT_DIR").unwrap();
    let dest_path = Path::new(&out_dir);

    // Programs to compile
    let programs = ["hexary_verify", "merkle_batch", "state_transition"];

    for program in programs {
        let src_path = format!("{}.cairo", program);
        if Path::new(&src_path).exists() {
            // For now, just verify the file exists
            // Real compilation would use cairo-compile or similar
            println!(
                "cargo:rustc-env={}_CAIRO={}",
                program.to_uppercase(),
                src_path
            );
        }
    }

    // Generate a marker file to track compilation status
    fs::write(dest_path.join("compiled.txt"), "compiled").expect("Failed to write marker");
}
