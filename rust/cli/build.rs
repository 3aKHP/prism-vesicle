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

    println!("cargo:rustc-env=VESICLE_PRODUCT_VERSION={product_version}");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    embed_windows_brand_resources(&product_version);
}

fn embed_windows_brand_resources(product_version: &str) {
    let (major, minor, patch) = parse_numeric_version(product_version);
    let version_dots = format!("{major}.{minor}.{patch}.0");
    let version_commas = format!("{major},{minor},{patch},0");

    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));
    let icon_rel = manifest_dir
        .join("..")
        .join("..")
        .join("brand")
        .join("windows")
        .join("prism-vesicle.ico");
    if !icon_rel.is_file() {
        panic!(
            "Windows brand icon missing at {}; refusing to build an unbranded Windows binary.",
            icon_rel.display()
        );
    }
    let icon_canonical = fs::canonicalize(&icon_rel).unwrap_or_else(|err| {
        panic!(
            "Failed to canonicalize Windows brand icon {}: {err}",
            icon_rel.display()
        )
    });
    let icon_escaped = escape_rc_path(&icon_canonical);

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set"));
    let rc_path = out_dir.join("prism-vesicle.rc");
    let rc_content = render_rc_script(&icon_escaped, &version_commas, &version_dots);
    fs::write(&rc_path, rc_content)
        .unwrap_or_else(|err| panic!("Failed to write {}: {err}", rc_path.display()));

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let compiled = compile_rc_file(&rc_path, &out_dir, &target_arch, &target_env);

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

fn escape_rc_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    // Strip Windows verbatim path prefixes (`\\?\C:\...` -> `C:\...`,
    // `\\?\UNC\server\share` -> `\\server\share`) that older resource compilers reject.
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(drive) = raw.strip_prefix(r"\\?\") {
        drive.to_owned()
    } else {
        raw.into_owned()
    };
    stripped.replace('\\', r"\\").replace('"', r#"\""#)
}

fn render_rc_script(escaped_ico_path: &str, version_commas: &str, version_dots: &str) -> String {
    format!(
        r#"1 ICON "{escaped_ico_path}"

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

fn compile_rc_file(rc_path: &Path, out_dir: &Path, target_arch: &str, target_env: &str) -> PathBuf {
    let compiler = find_resource_compiler(target_arch).unwrap_or_else(|| {
        panic!(
            "No Windows resource compiler (rc.exe, llvm-rc, or windres) found; \
             cannot embed Windows PE brand icon and VersionInfo into prism-vesicle.exe."
        )
    });

    let (output_path, mut cmd) = match compiler {
        ResourceCompiler::MsRc(exe) => {
            let res = out_dir.join("prism-vesicle.res");
            let mut command = Command::new(&exe);
            command.arg("/nologo").arg("/fo").arg(&res).arg(rc_path);
            (res, command)
        }
        ResourceCompiler::LlvmRc(exe) => {
            let res = out_dir.join("prism-vesicle.res");
            let mut command = Command::new(&exe);
            command.arg("/fo").arg(&res).arg(rc_path);
            (res, command)
        }
        ResourceCompiler::Windres(exe) => {
            let use_coff = target_env == "gnu";
            let out = out_dir.join(if use_coff {
                "prism-vesicle.res.o"
            } else {
                "prism-vesicle.res"
            });
            let mut command = Command::new(&exe);
            command
                .arg("-O")
                .arg(if use_coff { "coff" } else { "res" })
                .arg("-i")
                .arg(rc_path)
                .arg("-o")
                .arg(&out);
            (out, command)
        }
    };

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
    if !output_path.is_file() {
        panic!(
            "Windows resource compiler succeeded but did not produce {}.",
            output_path.display()
        );
    }
    output_path
}

fn find_resource_compiler(target_arch: &str) -> Option<ResourceCompiler> {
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
