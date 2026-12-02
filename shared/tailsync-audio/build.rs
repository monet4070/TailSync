use std::{
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
};
fn collect(path: &Path, files: &mut Vec<PathBuf>) {
    if path.is_dir() {
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                collect(&entry.path(), files);
            }
        }
    } else if path.is_file() {
        files.push(path.to_owned());
    }
}
fn main() {
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../..");
    let mut files = Vec::new();
    for relative in [
        "shared/tailsync-opus/src",
        "shared/tailsync-opus/build.rs",
        "shared/tailsync-opus/vendor/opus-1.6.1/package_version",
        "shared/tailsync-audio/src",
        "tools/audio-worker/src",
        "shared/platform-audio.rs",
        "shared/schema/local-commands.json",
        "macos/audio-native/AudioNative.swift",
        "Cargo.lock",
        "macos/swift-ui/Sources/TailSync/Views/AudioRelayView.swift",
        "macos/swift-ui/Sources/TailSync/Views/AudioRelayController.swift",
        "windows/native-ui/TailSync.Wpf/AudioRelayView.cs",
        "windows/native-ui/TailSync.Wpf/AudioRelayController.cs",
    ] {
        println!("cargo:rerun-if-changed={}", root.join(relative).display());
        collect(&root.join(relative), &mut files);
    }
    files.sort();
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    for path in files {
        path.strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/")
            .hash(&mut hash);
        if let Ok(s) = std::fs::read_to_string(&path) {
            s.replace("\r\n", "\n").hash(&mut hash);
        }
    }
    println!(
        "cargo:rustc-env=TAILSYNC_AUDIO_SOURCE_ID=audio-{:016x}",
        hash.finish()
    );
}
