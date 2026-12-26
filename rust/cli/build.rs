use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=VESICLE_PRODUCT_VERSION");
    println!("cargo:rerun-if-changed=../../brand/windows/prism-vesicle.ico");

    let product_version = env::var("VESICLE_PRODUCT_VERSION")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION must be set by Cargo")
        });

    if product_version.chars().any(char::is_control) {
        panic!("VESICLE_PRODUCT_VERSION must not contain control characters.");
    }
    let (major, minor, patch) = parse_numeric_version(&product_version);

    println!("cargo:rustc-env=VESICLE_PRODUCT_VERSION={product_version}");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    embed_windows_brand_resources(major, minor, patch);
}

fn embed_windows_brand_resources(major: u16, minor: u16, patch: u16) {
    let version_dots = format!("{major}.{minor}.{patch}.0");
    let version_commas = format!("{major},{minor},{patch},0");

    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));
    let icon_source = manifest_dir
        .join("..")
        .join("..")
        .join("brand")
        .join("windows")
        .join("prism-vesicle.ico");
    if !icon_source.is_file() {
        panic!(
            "Windows brand icon missing at {}; refusing to build an unbranded Windows binary.",
            icon_source.display()
        );
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set"));
    let staged_icon = out_dir.join("prism-vesicle.ico");
    fs::copy(&icon_source, &staged_icon).unwrap_or_else(|err| {
        panic!(
            "Failed to stage Windows brand icon {} -> {}: {err}",
            icon_source.display(),
            staged_icon.display()
        )
    });

    let rc_path = out_dir.join("prism-vesicle.rc");
    let rc_content = render_rc_script(&version_commas, &version_dots);
    fs::write(&rc_path, rc_content)
        .unwrap_or_else(|err| panic!("Failed to write {}: {err}", rc_path.display()));

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let compiled = compile_rc_file(&out_dir, &target_arch, &target_env);

    println!(
        "cargo:rustc-link-arg-bin=prism-vesicle={}",
        compiled.display()
    );
}

fn parse_numeric_version(version: &str) -> (u16, u16, u16) {
    let core = version.split(['-', '+']).next().unwrap_or("");
    let parts: Vec<u16> = core
        .split('.')
        .filter_map(|part| part.parse::<u16>().ok())
        .collect();
    if parts.len() != 3 || core.split('.').count() != 3 {
        panic!("Cannot derive a 4-part Windows PE file version from '{version}'.");
    }
    (parts[0], parts[1], parts[2])
}

fn render_rc_script(version_commas: &str, version_dots: &str) -> String {
    format!(
        r#"1 ICON "prism-vesicle.ico"

1 VERSIONINFO
FILEVERSION {version_commas}
PRODUCTVERSION {version_commas}
FILEFLAGSMASK 0x0000003FL
FILEFLAGS 0x0L
FILEOS 0x00040004L
FILETYPE 0x00000001L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "CompanyName", "3aKHP\0"
            VALUE "FileDescription", "Open-source Agent Harness host and TUI for durable Prism Engine workflows.\0"
            VALUE "FileVersion", "{version_dots}\0"
            VALUE "InternalName", "prism-vesicle\0"
            VALUE "LegalCopyright", "Copyright (c) 2026 3aKHP\0"
            VALUE "OriginalFilename", "vesicle.exe\0"
            VALUE "ProductName", "Prism Vesicle\0"
            VALUE "ProductVersion", "{version_dots}\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    )
}

enum ResourceCompiler {
    MsRc(PathBuf),
    LlvmRc(PathBuf),
    Windres(PathBuf),
}

fn compile_rc_file(out_dir: &Path, target_arch: &str, target_env: &str) -> PathBuf {
    let compiler = find_resource_compiler(target_arch, target_env).unwrap_or_else(|| {
        panic!(
            "No Windows resource compiler found for target_arch={target_arch} target_env={target_env}; \
             cannot embed Windows PE brand icon and VersionInfo into prism-vesicle.exe."
        )
    });

    let (output_name, mut cmd) = match compiler {
        ResourceCompiler::MsRc(exe) => {
            let mut command = Command::new(&exe);
            command
                .arg("/nologo")
                .arg("/c")
                .arg("65001")
                .arg("/fo")
                .arg("prism-vesicle.res")
                .arg("prism-vesicle.rc");
            ("prism-vesicle.res", command)
        }
        ResourceCompiler::LlvmRc(exe) => {
            let mut command = Command::new(&exe);
            command
                .arg("/fo")
                .arg("prism-vesicle.res")
                .arg("prism-vesicle.rc");
            ("prism-vesicle.res", command)
        }
        ResourceCompiler::Windres(exe) => {
            let use_coff = target_env == "gnu";
            let out_name = if use_coff {
                "prism-vesicle.res.o"
            } else {
                "prism-vesicle.res"
            };
            let mut command = Command::new(&exe);
            command
                .arg("-O")
                .arg(if use_coff { "coff" } else { "res" })
                .arg("-i")
                .arg("prism-vesicle.rc")
                .arg("-o")
                .arg(out_name);
            (out_name, command)
        }
    };

    cmd.current_dir(out_dir);
    let output = cmd
        .output()
        .unwrap_or_else(|err| panic!("Failed to invoke Windows resource compiler: {err}"));
    if !output.status.success() {
        panic!(
            "Windows resource compilation failed (exit {:?}).\nstdout: {}\nstderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    let output_path = out_dir.join(output_name);
    if !output_path.is_file() {
        panic!(
            "Windows resource compiler succeeded but did not produce {}.",
            output_path.display()
        );
    }
    output_path
}

fn find_resource_compiler(target_arch: &str, target_env: &str) -> Option<ResourceCompiler> {
    if target_env == "gnu" {
        let candidates: &[&str] = match target_arch {
            "x86_64" => &[
                "x86_64-w64-mingw32-windres.exe",
                "x86_64-w64-mingw32-windres",
                "windres.exe",
                "windres",
            ],
            "aarch64" => &[
                "aarch64-w64-mingw32-windres.exe",
                "aarch64-w64-mingw32-windres",
                "windres.exe",
                "windres",
            ],
            "x86" => &[
                "i686-w64-mingw32-windres.exe",
                "i686-w64-mingw32-windres",
                "windres.exe",
                "windres",
            ],
            _ => &["windres.exe", "windres"],
        };
        return find_in_path(candidates).map(ResourceCompiler::Windres);
    }

    if let Some(rc) = find_in_path(&["rc.exe"]) {
        return Some(ResourceCompiler::MsRc(rc));
    }
    if let Some(rc) = find_windows_sdk_rc(target_arch) {
        return Some(ResourceCompiler::MsRc(rc));
    }
    if let Some(llvm_rc) = find_in_path(&["llvm-rc.exe", "llvm-rc"]) {
        return Some(ResourceCompiler::LlvmRc(llvm_rc));
    }
    if let Some(windres) = find_in_path(&[
        "windres.exe",
        "windres",
        "x86_64-w64-mingw32-windres",
        "aarch64-w64-mingw32-windres",
    ]) {
        return Some(ResourceCompiler::Windres(windres));
    }
    None
}

fn find_in_path(candidates: &[&str]) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        for name in candidates {
            let full = dir.join(name);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}

fn find_windows_sdk_rc(target_arch: &str) -> Option<PathBuf> {
    let sdk_arch = match target_arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "x86",
        _ => "x64",
    };

    let mut kit_roots: Vec<PathBuf> = Vec::new();
    if let Some(sdk_dir) = env::var_os("WindowsSdkDir").filter(|v| !v.is_empty()) {
        kit_roots.push(PathBuf::from(sdk_dir));
    }
    kit_roots.push(PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10"));
    kit_roots.push(PathBuf::from(r"C:\Program Files\Windows Kits\10"));

    for root in kit_roots {
        let bin_dir = root.join("bin");
        if let Ok(entries) = fs::read_dir(&bin_dir) {
            let mut version_dirs: Vec<(Vec<u64>, PathBuf)> = entries
                .filter_map(Result::ok)
                .filter_map(|entry| {
                    let path = entry.path();
                    if !path.is_dir() {
                        return None;
                    }
                    let name = entry.file_name();
                    let name_str = name.to_str()?;
                    let key: Vec<u64> = name_str
                        .split('.')
                        .map(|part| part.parse::<u64>().ok())
                        .collect::<Option<Vec<_>>>()?;
                    if key.is_empty() {
                        return None;
                    }
                    Some((key, path))
                })
                .collect();
            version_dirs.sort_by(|left, right| right.0.cmp(&left.0));
            for (_, ver_dir) in version_dirs {
                let candidate = ver_dir.join(sdk_arch).join("rc.exe");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        let legacy = bin_dir.join(sdk_arch).join("rc.exe");
        if legacy.is_file() {
            return Some(legacy);
        }
    }
    None
}
