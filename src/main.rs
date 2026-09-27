use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::path::Path;
use std::thread;
use std::time::Duration;
use obfstr::obfstr;
use md5::{Digest, Md5};

fn main() {
    let args: Vec<String> = env::args().collect();

    let out_fd_str = args.get(2).cloned().unwrap_or_else(|| "1".to_string());
    let out_fd: i32 = out_fd_str.parse().unwrap_or(1);

    let mut zip_file = args.get(3).cloned().unwrap_or_default();

    if zip_file.is_empty() {
        for (key, value) in env::vars() {
            if key.to_lowercase().contains("zip") {
                zip_file = value;
                break;
            }
        }
    }

    if zip_file.is_empty() {
        let path = format!("/proc/self/fd/{}", out_fd);
        if let Ok(mut fd) = fs::OpenOptions::new().write(true).open(&path) {
            let _ = writeln!(fd, "ui_print !! Error: Installation package not found!");
        }
        std::process::exit(1);
    }

    let old_ld_path = env::var("LD_LIBRARY_PATH").unwrap_or_default();
    let new_ld_path = format!("/system/lib64:/system/lib:/vendor/lib64:/vendor/lib:{}", old_ld_path);
    env::set_var("LD_LIBRARY_PATH", &new_ld_path);

    let ui_print = |text: &str| {
        let path = format!("/proc/self/fd/{}", out_fd);
        if let Ok(mut fd) = fs::OpenOptions::new().write(true).open(&path) {
            let _ = writeln!(fd, "ui_print {}", text);
            let _ = writeln!(fd, "ui_print ");
        } else {
            println!("{}", text);
        }
    };

    let abort = |text: &str| {
        ui_print(obfstr!("============================================"));
        ui_print(&format!("{} {}", obfstr!("[FATAL ERROR]:"), text));
        ui_print(obfstr!("============================================"));
        std::process::exit(1);
    };

    ui_print(obfstr!("Target: Redmi/lineage_stone/stone:17/CQ2A.260915.001-CP2A.260605.016/eng.rimaki:userdebug/release-keys"));
    ui_print(obfstr!("------------------------------------------"));
    ui_print(obfstr!("	Rom: HyperOS 4.0.7.0.XPKCNXM 		"));
    ui_print(obfstr!("	From: Redmi K90				"));
    ui_print(obfstr!("	Android: 17 CP2A.260605.016		"));
    ui_print(obfstr!("------------------------------------------"));

    // Verify MD5 integrity from ZIP filename
    let file_name = Path::new(&zip_file)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");

    let stem = if file_name.to_lowercase().ends_with(".zip") {
        &file_name[..file_name.len() - 4]
    } else {
        abort("Installation package must be a .zip file!");
        ""
    };

    let expected_hash = stem.rsplit('-').next().unwrap_or("");
    if expected_hash.len() != 10 || !expected_hash.chars().all(|c| c.is_ascii_hexdigit()) {
        abort("Zip is Corrupted!");
    }

    let mut hasher = Md5::new();
    let zip_handle = match fs::File::open(&zip_file) {
        Ok(f) => f,
        Err(_) => {
            abort("Zip is Corrupted!");
            return;
        }
    };

    let mut reader = std::io::BufReader::with_capacity(2 * 1024 * 1024, zip_handle);
    let mut buffer = vec![0u8; 1024 * 1024];

    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buffer[..n]),
            Err(_) => {
                abort("Zip is Corrupted!");
            }
        }
    }

    let calculated_digest = hasher.finalize();
    let calculated_full_md5: String = calculated_digest.iter().map(|b| format!("{:02x}", b)).collect();
    let calculated_hash = &calculated_full_md5[..10];

    if !calculated_hash.eq_ignore_ascii_case(expected_hash) {
        abort("Zip is Corrupted!");
    }


    let bin_tmp = "/tmp/bin";
    let _ = fs::create_dir_all(bin_tmp);

    // Bootstrap tools using system unzip
    let bootstrap_status = Command::new("unzip")
        .args(&["-o", &zip_file, "bin/*", "-d", "/tmp/"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    if !bootstrap_status.map(|s| s.success()).unwrap_or(false) {
        abort("Damn, couldn't extract installer binaries from the ZIP!");
    }

    for tool in &["lptools", "bootctl", "unzip_64"] {
        let tool_path = format!("{}/{}", bin_tmp, tool);
        if !Path::new(&tool_path).exists() {
            abort(&format!("Bruh, missing required tool '{}' in bootstrap!", tool));
        }
        if let Err(e) = fs::set_permissions(&tool_path, fs::Permissions::from_mode(0o755)) {
            abort(&format!("Failed to chmod '{}' (perms denied?): {}", tool, e));
        }
    }

    let lptool = format!("{}/lptools", bin_tmp);
    let bctl = format!("{}/bootctl", bin_tmp);
    let unzip_s = format!("{}/unzip_64", bin_tmp); // This is now our static 7za
    let rprop = "/system/bin/resetprop";

    let static_parts = ["boot", "vendor_boot", "dtbo"];

    // Scan ZIP once using 7za l -slt to auto-discover logical & kernel images before nuking anything
    let list_output = match Command::new(&unzip_s)
        .args(&["l", "-slt", &zip_file])
        .output()
    {
        Ok(out) if out.status.success() => out,
        Ok(_) => {
            abort("Failed to inspect ZIP contents!");
            std::process::exit(1);
        }
        Err(e) => {
            abort(&format!("Failed to run archive tool: {}", e));
            std::process::exit(1);
        }
    };

    let mut logical_images: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut static_images: BTreeMap<String, String> = BTreeMap::new();

    {
        let out_str = String::from_utf8_lossy(&list_output.stdout);
        let mut in_entries = false;
        let mut cur_path = String::new();
        let mut cur_size = String::new();

        let mut commit_entry = |path: &mut String, size: &mut String| {
            if !path.is_empty() && !size.is_empty() && size != "0" {
                let is_in_images = path.starts_with("images/");
                let rel = path.strip_prefix("images/").unwrap_or(path.as_str());
                if !rel.contains('/') {
                    if let Some(part_name) = rel.strip_suffix(".img") {
                        if !part_name.is_empty() {
                            if static_parts.contains(&part_name) {
                                if is_in_images || !static_images.contains_key(part_name) {
                                    static_images.insert(part_name.to_string(), path.clone());
                                }
                            } else if is_in_images || !logical_images.contains_key(part_name) {
                                logical_images.insert(part_name.to_string(), (path.clone(), size.clone()));
                            }
                        }
                    }
                }
            }
            path.clear();
            size.clear();
        };

        for line in out_str.lines() {
            let trimmed = line.trim();
            if !in_entries {
                if trimmed.starts_with("----------") {
                    in_entries = true;
                }
                continue;
            }
            if trimmed.is_empty() {
                commit_entry(&mut cur_path, &mut cur_size);
            } else if let Some(val) = trimmed.strip_prefix("Path = ") {
                commit_entry(&mut cur_path, &mut cur_size);
                cur_path = val.trim().to_string();
            } else if let Some(val) = trimmed.strip_prefix("Size = ") {
                cur_size = val.trim().to_string();
            }
        }
        commit_entry(&mut cur_path, &mut cur_size);
    }

    if logical_images.is_empty() {
        abort("No logical partition images found in the ZIP!");
    }

    let unmount_partition = |mount_point: &str| {
        // Force lazy unmount (Toybox frees loop devices by default, -D prevents it)
        let _ = Command::new("umount")
            .args(&["-l", "-f", mount_point])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    };

    let cur_slot_output = Command::new(&bctl)
        .arg("get-current-slot")
        .output();

    let cur_slot_res = match cur_slot_output {
        Ok(out) if out.status.success() => out,
        Ok(out) => {
            let err_msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
            abort(&format!("bootctl failed to get current slot: {}", err_msg));
            std::process::exit(1);
        }
        Err(e) => {
            abort(&format!("Failed to execute bootctl: {}", e));
            std::process::exit(1);
        }
    };
    let cur_slot_num = String::from_utf8_lossy(&cur_slot_res.stdout).trim().to_string();

    let (l_cur, l_suffix, u_suffix, target_idx);
    if cur_slot_num == "0" {
        l_cur = "a"; l_suffix = "b"; u_suffix = "B"; target_idx = "1";
    } else {
        l_cur = "b"; l_suffix = "a"; u_suffix = "A"; target_idx = "0";
    }
    let target_group = format!("qti_dynamic_partitions_{}", l_suffix);

    ui_print(&format!("{} {}", obfstr!("Current Slot:"), l_cur.to_uppercase()));
    ui_print(&format!("{} {}", obfstr!("Target Slot:"), u_suffix));

    let _ = Command::new(rprop).args(&["ro.boot.slot_suffix", &format!("_{}", l_suffix)]).status();

    ui_print(obfstr!("Nuking old dynamic partitions..."));

    let mut partitions_to_purge = BTreeSet::new();

    // Dynamic discovery from lptools --get-info across slots, suffixes, and explicit QTI groups
    let info_queries: &[&[&str]] = &[
        &["--slot", "0", "--suffix", "_a", "--get-info"],
        &["--slot", "1", "--suffix", "_b", "--get-info"],
        &["--slot", "0", "--suffix", "_a", "--group", "qti_dynamic_partitions_a", "--get-info"],
        &["--slot", "1", "--suffix", "_b", "--group", "qti_dynamic_partitions_b", "--get-info"],
        &["--slot", "0", "--suffix", "_b", "--group", "qti_dynamic_partitions_b", "--get-info"],
        &["--slot", "1", "--suffix", "_a", "--group", "qti_dynamic_partitions_a", "--get-info"],
    ];

    for query_args in info_queries {
        if let Ok(output) = Command::new(&lptool).args(*query_args).output() {
            let out_str = String::from_utf8_lossy(&output.stdout);
            for line in out_str.lines() {
                if let Some(pos) = line.find("NamePartInGroup->") {
                    let after = &line[pos + "NamePartInGroup->".len()..];
                    if let Some(name) = after.split_whitespace().next() {
                        let name = name.trim();
                        if !name.is_empty() {
                            partitions_to_purge.insert(name.to_string());
                            if let Some(base) = name.strip_suffix("_a") {
                                partitions_to_purge.insert(format!("{}_b", base));
                            } else if let Some(base) = name.strip_suffix("_b") {
                                partitions_to_purge.insert(format!("{}_a", base));
                            }
                        }
                    }
                }
            }
        }
    }

    for part_name in &partitions_to_purge {
        let base_name = part_name
            .strip_suffix("_a")
            .or_else(|| part_name.strip_suffix("_b"))
            .unwrap_or(part_name);

        unmount_partition(&format!("/{}", base_name));
        if base_name == "system" {
            unmount_partition("/system_root");
        }

        let _ = Command::new(&lptool).args(&["--slot", "0", "--unmap", part_name]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        let _ = Command::new(&lptool).args(&["--slot", "1", "--unmap", part_name]).stdout(Stdio::null()).stderr(Stdio::null()).status();

        let _ = Command::new(&lptool).args(&["--slot", "0", "--remove", part_name]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        let _ = Command::new(&lptool).args(&["--slot", "1", "--remove", part_name]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }

    let _ = Command::new(&lptool).args(&["--slot", "0", "--clear-cow"]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    let _ = Command::new(&lptool).args(&["--slot", "1", "--clear-cow"]).stdout(Stdio::null()).stderr(Stdio::null()).status();

    ui_print(obfstr!("Flashing logical partitions..."));

    for (part, (img_path, size_str)) in &logical_images {
        let target_part = format!("{}_{}", part, l_suffix);

        let size_num: u64 = size_str.parse().unwrap_or(0);
        if size_num == 0 {
            abort(&format!("Can't read size for '{}' (Is your ZIP broken?)", part));
        }

        let size_mb = size_num / 1048576;
        ui_print(&format!("{} {}: [{} MB]", obfstr!("Flashing"), part, size_mb));
        
        let create_status = Command::new(&lptool)
            .args(&["--slot", target_idx, "--suffix", &format!("_{}", l_suffix), "--group", &target_group, "--create", &target_part, &size_str])
            .status();

        if !create_status.map(|s| s.success()).unwrap_or(false) {
            let resize_status = Command::new(&lptool)
                .args(&["--slot", target_idx, "--suffix", &format!("_{}", l_suffix), "--group", &target_group, "--resize", &target_part, &size_str])
                .status();
            
            if !resize_status.map(|s| s.success()).unwrap_or(false) {
                abort(&format!("Not enough space in super partition for '{}'!", part));
            }
        }
        
        let _ = Command::new(&lptool)
            .args(&["--slot", target_idx, "--suffix", &format!("_{}", l_suffix), "--group", &target_group, "--map", &target_part])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        
        // We do not abort if --map returns non-zero, because some lptools binaries map during --create
        // or return non-zero if already mapped. We rely on the node_found check below.
        
        let mapper_path = format!("/dev/block/mapper/{}", target_part);
        let mut node_found = false;
        for _ in 0..50 { // 50 * 100ms = 5 seconds timeout
            if Path::new(&mapper_path).exists() {
                node_found = true;
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        
        if !node_found {
            abort(&format!("Device node for '{}' didn't show up in time! udev issue?", part));
        }
        
        // 7za x -so zipfile path | dd ...
        let mut unzip_proc = match Command::new(&unzip_s)
            .args(&["x", "-so", &zip_file, &img_path])
            .stdout(Stdio::piped())
            .spawn()
        {
            Ok(p) => p,
            Err(e) => {
                abort(&format!("Failed to open data stream for '{}': {}", part, e));
                std::process::exit(1);
            }
        };

        let unzip_stdout = match unzip_proc.stdout.take() {
            Some(s) => s,
            None => {
                abort(&format!("Failed to open data source for '{}'!", part));
                std::process::exit(1);
            }
        };

        let dd_status = Command::new("dd")
            .args(&[&format!("of={}", mapper_path), "bs=1M", "conv=fsync"])
            .stdin(unzip_stdout)
            .status();
        
        let unzip_status = unzip_proc.wait();
        
        let dd_ok = dd_status.map(|s| s.success()).unwrap_or(false);
        let unzip_ok = unzip_status.map(|s| s.success()).unwrap_or(false);

        if !dd_ok || !unzip_ok {
            abort(&format!("Flashing '{}' failed! (unzip: {}, dd: {})", part, unzip_ok, dd_ok));
        }
        
        let _ = Command::new(&lptool)
            .args(&["--slot", target_idx, "--suffix", &format!("_{}", l_suffix), "--unmap", &target_part])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    ui_print(obfstr!("Flashing kernel images..."));
    for spart in &static_parts {
        if let Some(simg_path) = static_images.get(*spart) {
            let target_spart = format!("{}_{}", spart, l_suffix);
            ui_print(&format!("{} {}", obfstr!("Flashing"), spart));
            let mut unzip_static = match Command::new(&unzip_s)
                .args(&["x", "-so", &zip_file, simg_path])
                .stdout(Stdio::piped())
                .spawn()
            {
                Ok(p) => p,
                Err(e) => {
                    abort(&format!("Failed to open kernel stream for '{}': {}", spart, e));
                    std::process::exit(1);
                }
            };

            let unzip_static_stdout = match unzip_static.stdout.take() {
                Some(s) => s,
                None => {
                    abort(&format!("Failed to open kernel source for '{}'!", spart));
                    std::process::exit(1);
                }
            };

            let dd_status = Command::new("dd")
                .args(&[&format!("of=/dev/block/by-name/{}", target_spart), "bs=1M", "conv=fsync"])
                .stdin(unzip_static_stdout)
                .status();

            let unzip_status = unzip_static.wait();

            let dd_ok = dd_status.map(|s| s.success()).unwrap_or(false);
            let unzip_ok = unzip_status.map(|s| s.success()).unwrap_or(false);

            if !dd_ok || !unzip_ok {
                abort(&format!("Kernel flash failed on '{}'! (unzip: {}, dd: {})", spart, unzip_ok, dd_ok));
            }
        }
    }

    ui_print(obfstr!("Wrapping things up..."));
    ui_print(&format!("{} {}", obfstr!("Switching active slot to:"), u_suffix));
    let set_slot_status = Command::new(&bctl).args(&["set-active-boot-slot", target_idx]).status();
    if !set_slot_status.map(|s| s.success()).unwrap_or(false) {
        abort("Failed to switch active boot slot! You might bootloop.");
    }
    let _ = Command::new(rprop).args(&["ro.boot.slot_suffix", &format!("_{}", l_cur)]).status();

    ui_print(obfstr!("============================================"));
    ui_print(obfstr!("Success Flash, This rom had a bug, enjoy!   "));
    ui_print(obfstr!("============================================"));
    std::process::exit(0);
}
