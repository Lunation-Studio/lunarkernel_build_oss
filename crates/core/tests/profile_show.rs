// SPDX-License-Identifier: Apache-2.0
//! `lunar profile show --resolved` on the profiles of this repository,
//! against a small vendor working tree written by the test (no network, no
//! vendor clone).

use std::fs;
use std::path::{Path, PathBuf};

use lunar_core::build::show;
use lunar_core::build::vendor::VendorInput;
use lunar_core::config::Project;
use lunar_core::infra::home::Home;

fn fixture_project() -> PathBuf {
    workspace().join("tests/fixtures/project")
}

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn tmp(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("profile-show-tests")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Whether the sandbox tests run: bubblewrap is in PATH. Without it they
/// are skipped only with `LUNAR_TEST_SKIP_SANDBOX=1`. The fixture vendor's
/// module blocklist plugin runs its build hooks in the sandbox.
fn bwrap_or_skip(test: &str) -> bool {
    let found = std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("bwrap").is_file()));
    if found {
        return true;
    }
    if std::env::var("LUNAR_TEST_SKIP_SANDBOX").as_deref() == Ok("1") {
        eprintln!("{test}: skipped: bwrap is not in PATH and LUNAR_TEST_SKIP_SANDBOX=1");
        return false;
    }
    panic!(
        "{test} tests the plugin sandbox and needs bubblewrap (bwrap in PATH); install it, or set \
         LUNAR_TEST_SKIP_SANDBOX=1 to skip the sandbox tests"
    );
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// A feature with the support, stock replacements and preset of the real one.
fn feature(vendor: &Path, name: &str, modes: &str, branches: &str, extra: &str) {
    write(
        &vendor.join(name).join("manifest.toml"),
        &format!(
            "name = \"{name}\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n[support]\nmodes = {modes}\nbranches = {branches}\n[relations]\n{extra}"
        ),
    );
    write(
        &vendor.join(name).join("config.toml"),
        "[fixture]\ntype = \"bool\"\n",
    );
    write(&vendor.join(name).join("build.toml"), "");
    write(
        &vendor.join(name).join("README.md"),
        &format!("# {name}\n\nA fixture.\n"),
    );
}

fn vendor_tree(dir: &Path) -> PathBuf {
    let vendor = dir.join("vendor");
    let b612 = "[\"android16-6.12\"]";
    feature(
        &vendor,
        "core/hooks",
        "[\"builtin\"]",
        "[\"*\"]",
        "[preset]\nLUNAR_CORE_HOOKS = \"y\"\n",
    );
    feature(
        &vendor,
        "core/info",
        "[\"builtin\", \"module\"]",
        "[\"*\"]",
        "[preset]\nLUNAR_CORE_INFO = \"y\"\n",
    );
    feature(
        &vendor,
        "sched/proxy_exec_off",
        "[\"builtin\"]",
        "[\"android17-6.18\"]",
        "[preset]\nLUNAR_SCHED_PROXY_EXEC_OFF = \"y\"\n",
    );
    feature(
        &vendor,
        "misc/ntsync",
        "[\"builtin\"]",
        "[\"android17-6.18\"]",
        "[stock]\nreplaces = [\"mi_ntsync\"]\n[preset]\nLUNAR_MISC_NTSYNC = \"y\"\n",
    );
    write(
        &vendor.join("core/blocklist/manifest.toml"),
        "name = \"Blocklist\"\nplugin = \"module-blocklist\"\nlicense = { spdx = \"GPL-2.0\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"android14-6.1\", \"android15-6.6\", \"android16-6.12\", \"android17-6.18\"]\n[preset]\nenable = true\n",
    );
    write(
        &vendor.join("core/blocklist/README.md"),
        "# Fixture\n\nA fixture.\n",
    );
    write(
        &vendor.join("core/blocklist/config.toml"),
        "[enable]\n[names]\ntype = \"string\"\n",
    );
    write(&vendor.join("core/blocklist/build.toml"), "");
    feature(
        &vendor,
        "oems/xiaomi/mm/zram/extm",
        "[\"builtin\"]",
        "[\"android14-6.1\"]",
        "[stock]\nreplaces = [\"zram\", \"zsmalloc\"]\n[preset]\nLUNAR_XIAOMI_MM_ZRAM_EXTM = \"y\"\nZRAM = \"m\"\n",
    );
    feature(
        &vendor,
        "oems/xiaomi/mm/zram/tiered",
        "[\"builtin\"]",
        b612,
        "[stock]\nreplaces = [\"zram\", \"zsmalloc\"]\n[preset]\nLUNAR_XIAOMI_MM_ZRAM_TIERED = \"y\"\n",
    );
    for name in [
        "oems/xiaomi/fs/erofs_stats",
        "oems/xiaomi/fs/f2fs_stats",
        "oems/xiaomi/fs/f2fs_prio",
        "oems/xiaomi/fs/f2fs_report",
        "oems/xiaomi/mm/thp_compact",
        "oems/xiaomi/block/sfi_tag_limit",
        "oems/xiaomi/block/fast_discard",
    ] {
        feature(&vendor, name, "[\"builtin\"]", b612, "");
    }
    // Features of the aurora 6.18 daily-use profile.
    for name in [
        "core/module_layer",
        "security/fscrypt_legacy_provisioning",
        "security/selinux_legacy_firmware_load",
        "mm/direct_map_uncached",
        "oems/xiaomi/ipc/binder_prio",
        "oems/xiaomi/sched/proc_exit",
        "oems/xiaomi/sched/mpam",
        "oems/xiaomi/mm/lb",
        "oems/xiaomi/block/io_stats",
        "oems/xiaomi/block/cpq_two_group",
        // The aurora debug_ext test profile adds these two.
        "oems/xiaomi/debug/trace_ext",
        "oems/xiaomi/tests/debug/trace_ext_fixture",
    ] {
        feature(
            &vendor,
            name,
            "[\"builtin\", \"module\"]",
            "[\"android17-6.18\"]",
            "",
        );
    }
    let rust = "[\"android16-6.12\", \"android17-6.18\"]";
    let tof = vendor.join("oems/xiaomi/hw/stmvl53l5");
    write(
        &tof.join("manifest.toml"),
        r#"name = "Test ToF sensor"
license = { spdx = "GPL-2.0-only" }
[origin]
kind = "original"
[support]
modes = ["builtin", "module"]
branches = ["android17-6.18"]
[relations]
requires = ["rust/lunar"]
[stock]
replaces = ["stmvl53l5"]
[boot]
binds = { none = "a fixture" }
[preset]
enable = true
"#,
    );
    write(&tof.join("README.md"), "# Fixture\n\nA fixture.\n");
    write(&tof.join("config.toml"), "[enable]\n");
    write(&tof.join("build.toml"), "");
    feature(
        &vendor,
        "rust/lunar",
        "[\"builtin\"]",
        rust,
        "[preset]\nLUNAR_RUST_LUNAR = \"y\"\n",
    );
    for (path, symbol) in [
        ("oems/xiaomi/hw/jingshang", "LUNAR_XIAOMI_HW_JINGSHANG"),
        ("oems/xiaomi/hw/mi_t1", "LUNAR_XIAOMI_HW_MI_T1"),
        ("oems/xiaomi/hw/wifi_gpio", "LUNAR_XIAOMI_HW_WIFI_GPIO"),
    ] {
        feature(
            &vendor,
            path,
            "[\"builtin\", \"module\"]",
            "[\"android17-6.18\"]",
            &format!(
                "requires = [\"rust/lunar\"]\n[preset]\n{symbol} = \"y\"\n[boot]\nbinds = {{ none = \"a fixture\" }}\n"
            ),
        );
    }
    feature(
        &vendor,
        "tests/rust/hwid",
        "[\"module\"]",
        "[\"android17-6.18\"]",
        "[preset]\nLUNAR_SAMPLE_HWID = \"m\"\n",
    );
    for name in ["miicmpfilter", "minet", "sla", "miwill"] {
        let dir = vendor.join("oems/xiaomi/net").join(name);
        write(
            &dir.join("manifest.toml"),
            &format!(
                "name = \"{name}\"\nlicense = {{ spdx = \"GPL-2.0\" }}\n\
                 [origin]\nkind = \"original\"\n\
                 [support]\nbranches = [\"android17-6.18\"]\nmodes = [\"builtin\", \"module\"]\n\
                 [relations]\nrequires = [\"rust/lunar\"]\n[stock]\nreplaces = [\"{name}\"]\n\
                 [preset]\nenable = true\n"
            ),
        );
        write(&dir.join("README.md"), "# Fixture\n\nA fixture.\n");
        write(&dir.join("config.toml"), "[enable]\n");
        write(&dir.join("build.toml"), "");
    }
    for (name, symbol) in [
        ("tests/rust/sync", "LUNAR_TESTS_RUST_SYNC"),
        ("tests/rust/api", "LUNAR_TESTS_RUST_API"),
        ("tests/rust/platform", "LUNAR_TESTS_RUST_PLATFORM"),
        ("tests/rust/vh", "LUNAR_TESTS_RUST_VH"),
        ("tests/rust/res", "LUNAR_TESTS_RUST_RES"),
        ("tests/rust/dbg", "LUNAR_TESTS_RUST_DBG"),
        ("tests/rust/i2c", "LUNAR_TESTS_RUST_I2C"),
        ("tests/rust/pwm", "LUNAR_TESTS_RUST_PWM"),
        ("tests/rust/shim", "LUNAR_TESTS_RUST_SHIM"),
    ] {
        feature(
            &vendor,
            name,
            "[\"module\"]",
            rust,
            &format!("requires = [\"rust/lunar\"]\n[preset]\n{symbol} = \"m\"\n"),
        );
    }
    feature(
        &vendor,
        "tests/rust/api_builtin",
        "[\"builtin\"]",
        rust,
        "requires = [\"rust/lunar\"]\n[preset]\nLUNAR_TESTS_RUST_API_BUILTIN = \"y\"\n",
    );
    for (name, modes, symbol) in [
        ("core/ext", "[\"builtin\"]", "LUNAR_CORE_EXT = \"y\""),
        (
            "tests/core/ext_builtin",
            "[\"builtin\"]",
            "LUNAR_TESTS_CORE_EXT_BUILTIN = \"y\"",
        ),
        (
            "tests/core/ext_module",
            "[\"module\"]",
            "LUNAR_TESTS_CORE_EXT_MODULE = \"m\"",
        ),
        ("core/stats", "[\"builtin\"]", "LUNAR_CORE_STATS = \"y\""),
        ("core/state", "[\"builtin\"]", "LUNAR_CORE_STATE = \"y\""),
        ("core/ctx", "[\"builtin\"]", "LUNAR_CORE_CTX = \"y\""),
        ("core/boost", "[\"builtin\"]", "LUNAR_CORE_BOOST = \"y\""),
        ("core/userd", "[\"builtin\"]", "LUNAR_CORE_USERD = \"y\""),
        (
            "tests/core/coord",
            "[\"builtin\"]",
            "LUNAR_TESTS_CORE_COORD = \"y\"",
        ),
        (
            "tests/core/coord_mod",
            "[\"module\"]",
            "LUNAR_TESTS_CORE_COORD_MOD = \"m\"",
        ),
        (
            "platform/panel_state",
            "[\"builtin\"]",
            "LUNAR_PLATFORM_PANEL_STATE = \"y\"",
        ),
        (
            "tests/platform/panel_state",
            "[\"builtin\"]",
            "LUNAR_TESTS_PLATFORM_PANEL_STATE = \"y\"",
        ),
        (
            "tests/platform/panel_notifier",
            "[\"module\"]",
            "LUNAR_TESTS_PLATFORM_PANEL_NOTIFIER = \"m\"",
        ),
    ] {
        feature(&vendor, name, modes, rust, &format!("[preset]\n{symbol}\n"));
    }
    feature(
        &vendor,
        "oems/xiaomi/mm/dynamic_readahead",
        "[\"builtin\", \"module\"]",
        b612,
        "requires = [\"rust/lunar\"]\n[stock]\nreplaces = [\"dynamic_readahead\"]\n[preset]\nLUNAR_XIAOMI_MM_DYNAMIC_READAHEAD = \"y\"\n",
    );
    feature(
        &vendor,
        "oems/xiaomi/tests/mm/readahead_harness",
        "[\"module\"]",
        b612,
        "[preset]\nLUNAR_XIAOMI_TESTS_MM_DRA_HARNESS = \"m\"\n",
    );
    feature(
        &vendor,
        "oems/xiaomi/mm/kshrink_slabd",
        "[\"builtin\", \"module\"]",
        rust,
        "requires = [\"rust/lunar\"]\n[stock]\nreplaces = [\"kshrink_slabd\"]\n[preset]\nLUNAR_XIAOMI_MM_KSHRINK_SLABD = \"y\"\n",
    );
    for (path, module, symbol) in [
        (
            "oems/xiaomi/mm/unfairmem",
            "unfairmem",
            "LUNAR_XIAOMI_MM_UNFAIRMEM",
        ),
        (
            "oems/xiaomi/mm/swappiness_hint",
            "scene_swappiness",
            "LUNAR_XIAOMI_SWAPPINESS_HINT",
        ),
    ] {
        feature(
            &vendor,
            path,
            "[\"builtin\", \"module\"]",
            b612,
            &format!(
                "requires = [\"rust/lunar\"]\n[stock]\nreplaces = [\"{module}\"]\n[preset]\n{symbol} = \"y\"\n"
            ),
        );
    }
    feature(
        &vendor,
        "oems/xiaomi/tests/mm/reclaim_stub_harness",
        "[\"module\"]",
        b612,
        "[preset]\nLUNAR_XIAOMI_TESTS_MM_RECLAIM_HARNESS = \"m\"\n",
    );
    feature(
        &vendor,
        "oems/xiaomi/power/millet",
        "[\"builtin\", \"module\"]",
        "[\"android16-6.12\", \"android17-6.18\"]",
        "requires = [\"rust/lunar\"]\n[stock]\nreplaces = [\"millet_core\", \"binder_gki\", \"millet_pkg\", \"millet_binder\", \"millet_hs\", \"millet_sig\", \"millet_oem_cgroup\"]\n[preset]\nLUNAR_XIAOMI_POWER_MILLET = \"y\"\n",
    );
    // The aurora thermal test profile also builds powersave and
    // mi_thermal_interface on android17-6.18.
    let b612_618 = "[\"android16-6.12\", \"android17-6.18\"]";
    for (path, modules, symbol, branches) in [
        (
            "oems/xiaomi/power/powersave",
            "\"powersave\"",
            "LUNAR_XIAOMI_POWER_POWERSAVE",
            b612_618,
        ),
        (
            "oems/xiaomi/block/mi_wq_dynamic_priority",
            "\"mi_wq_dynamic_priority\"",
            "LUNAR_XIAOMI_BLOCK_MI_WQ_DYNAMIC_PRIORITY",
            b612,
        ),
        (
            "oems/xiaomi/power/mi_thermal_interface",
            "\"mi_thermal_interface\"",
            "LUNAR_XIAOMI_POWER_MI_THERMAL_INTERFACE",
            b612_618,
        ),
        (
            "oems/xiaomi/block/cpq",
            "\"cpq\"",
            "LUNAR_XIAOMI_BLOCK_CPQ",
            b612,
        ),
    ] {
        feature(
            &vendor,
            path,
            "[\"builtin\", \"module\"]",
            branches,
            &format!(
                "requires = [\"rust/lunar\"]\n[stock]\nreplaces = [{modules}]\n[preset]\n{symbol} = \"y\"\n"
            ),
        );
    }
    feature(
        &vendor,
        "oems/xiaomi/block/qos_limit",
        "[\"builtin\", \"module\"]",
        b612,
        "requires = [\"oems/xiaomi/block/cpq\"]\n[preset]\nLUNAR_XIAOMI_QOS_LIMIT = \"y\"\n",
    );
    for (path, symbol) in [
        (
            "oems/xiaomi/tests/power/freezer_harness",
            "LUNAR_SAMPLE_FREEZER_HARNESS",
        ),
        (
            "oems/xiaomi/tests/power/hw_hint_harness",
            "LUNAR_SAMPLE_HW_HINT_HARNESS",
        ),
        (
            "oems/xiaomi/tests/block/qos_limit_harness",
            "LUNAR_SAMPLE_QOS_LIMIT_HARNESS",
        ),
    ] {
        feature(
            &vendor,
            path,
            "[\"module\"]",
            b612,
            &format!("[preset]\n{symbol} = \"m\"\n"),
        );
    }
    for (path, module, symbol, requires) in [
        (
            "oems/xiaomi/sched/plat_base",
            "plat_common",
            "LUNAR_XIAOMI_PLAT_BASE",
            "\"rust/lunar\"",
        ),
        (
            "oems/xiaomi/sched/perf_actuator",
            "perf_actuator",
            "LUNAR_XIAOMI_SCHED_PERF_ACTUATOR",
            "\"rust/lunar\"",
        ),
        (
            "oems/xiaomi/sched/group_boost",
            "rtg",
            "LUNAR_XIAOMI_GROUP_BOOST",
            "\"rust/lunar\", \"oems/xiaomi/sched/plat_base\", \"oems/xiaomi/sched/perf_actuator\"",
        ),
        (
            "oems/xiaomi/sched/prio_boost",
            "vip_sched",
            "LUNAR_XIAOMI_PRIO_BOOST",
            "\"rust/lunar\", \"oems/xiaomi/sched/plat_base\", \"oems/xiaomi/sched/perf_actuator\"",
        ),
    ] {
        feature(
            &vendor,
            path,
            "[\"builtin\", \"module\"]",
            "[\"android16-6.12\", \"android17-6.18\"]",
            &format!(
                "requires = [{requires}]\n[stock]\nreplaces = [\"{module}\"]\n[preset]\n{symbol} = \"y\"\n"
            ),
        );
    }
    // The mainline backports used by the two backport test profiles.
    for (name, symbol) in [
        (
            "backport/mm/lru_drain_free_dead",
            "LUNAR_BACKPORT_MM_LRU_DRAIN_FREE_DEAD",
        ),
        (
            "backport/mm/mmap_miss_hit",
            "LUNAR_BACKPORT_MM_MMAP_MISS_HIT",
        ),
        (
            "backport/mm/anon_reuse_no_drain",
            "LUNAR_BACKPORT_MM_ANON_REUSE_NO_DRAIN",
        ),
        (
            "backport/mm/mglru_reclaim_loop",
            "LUNAR_BACKPORT_MM_MGLRU_RECLAIM_LOOP",
        ),
        ("backport/mm/classic_lru", "LUNAR_BACKPORT_MM_CLASSIC_LRU"),
        (
            "backport/mm/reclaim_fixes",
            "LUNAR_BACKPORT_MM_RECLAIM_FIXES",
        ),
        ("backport/mm/memcg_fixes", "LUNAR_BACKPORT_MM_MEMCG_FIXES"),
        ("backport/mm/swap_fixes", "LUNAR_BACKPORT_MM_SWAP_FIXES"),
        ("backport/mm/zram_fixes", "LUNAR_BACKPORT_MM_ZRAM_FIXES"),
        ("backport/mm/thp_fixes", "LUNAR_BACKPORT_MM_THP_FIXES"),
        ("backport/mm/mm_fixes", "LUNAR_BACKPORT_MM_MM_FIXES"),
        ("backport/mm/uabi_fixes", "LUNAR_BACKPORT_MM_UABI_FIXES"),
        (
            "backport/mm/large_folio_young",
            "LUNAR_BACKPORT_MM_LARGE_FOLIO_YOUNG",
        ),
        (
            "backport/block/block_fixes",
            "LUNAR_BACKPORT_BLOCK_BLOCK_FIXES",
        ),
        ("backport/fs/f2fs_fixes", "LUNAR_BACKPORT_FS_F2FS_FIXES"),
        ("backport/fs/erofs_fixes", "LUNAR_BACKPORT_FS_EROFS_FIXES"),
        (
            "backport/kernel/sched_fixes",
            "LUNAR_BACKPORT_KERNEL_SCHED_FIXES",
        ),
        (
            "backport/kernel/lock_fixes",
            "LUNAR_BACKPORT_KERNEL_LOCK_FIXES",
        ),
        ("backport/net/cve_fixes", "LUNAR_BACKPORT_NET_CVE_FIXES"),
        (
            "backport/kernel/cve_fixes",
            "LUNAR_BACKPORT_KERNEL_CVE_FIXES",
        ),
        ("backport/mm/cve_fixes", "LUNAR_BACKPORT_MM_CVE_FIXES"),
        ("backport/fs/cve_fixes", "LUNAR_BACKPORT_FS_CVE_FIXES"),
        (
            "backport/drivers/cve_fixes",
            "LUNAR_BACKPORT_DRIVERS_CVE_FIXES",
        ),
        // Not backports, but built in on both branches the same way: the
        // MGLRU bypassed memcg fix and the task vendor area reservation.
        ("mm/mglru_memcg_bypass", "LUNAR_MM_MGLRU_MEMCG_BYPASS"),
        ("sched/task_vendor_area", "LUNAR_SCHED_TASK_VENDOR_AREA"),
    ] {
        feature(
            &vendor,
            name,
            "[\"builtin\"]",
            "[\"android16-6.12\", \"android17-6.18\"]",
            &format!("[preset]\n{symbol} = \"y\"\n"),
        );
    }
    feature(
        &vendor,
        "backport/block/sysfs_limits_lock",
        "[\"builtin\"]",
        b612,
        "[preset]\nLUNAR_BACKPORT_BLOCK_SYSFS_LIMITS_LOCK = \"y\"\n",
    );
    feature(
        &vendor,
        "backport/block/cve_fixes",
        "[\"builtin\"]",
        "[\"android17-6.18\"]",
        "[preset]\nLUNAR_BACKPORT_BLOCK_CVE_FIXES = \"y\"\n",
    );
    feature(
        &vendor,
        "mm/lru_gen_promote",
        "[\"builtin\"]",
        b612,
        "[preset]\nLUNAR_MM_LRU_GEN_PROMOTE = \"y\"\n",
    );
    feature(
        &vendor,
        "sched/proxy_exec_on",
        "[\"builtin\"]",
        b612,
        "[preset]\nLUNAR_SCHED_PROXY_EXEC_ON = \"y\"\n",
    );
    feature(
        &vendor,
        "sched/walt",
        "[\"builtin\", \"module\"]",
        "[\"android16-6.12\", \"android17-6.18\"]",
        "[stock]\nreplaces = [\"sched_walt\"]\n[preset]\nLUNAR_SCHED_WALT = \"m\"\n",
    );
    feature(
        &vendor,
        "oems/xiaomi/sched/walt_tune",
        "[\"builtin\", \"module\"]",
        "[\"android16-6.12\", \"android17-6.18\"]",
        "[preset]\nLUNAR_XIAOMI_SCHED_WALT_EXT = \"m\"\n",
    );
    // Stand-ins for the stock socinfo and hwid modules, and the start of the
    // built-in WALT, of the WALT test profiles.
    for (name, modes, symbol) in [
        (
            "tests/platform/socinfo",
            "[\"module\"]",
            "LUNAR_TESTS_PLATFORM_SOCINFO = \"m\"",
        ),
        (
            "oems/xiaomi/tests/hw/board_id",
            "[\"module\"]",
            "LUNAR_XIAOMI_TESTS_HW_HWID = \"m\"",
        ),
        (
            "tests/sched/walt_start",
            "[\"builtin\"]",
            "LUNAR_TESTS_SCHED_WALT_START = \"y\"",
        ),
    ] {
        feature(
            &vendor,
            name,
            modes,
            "[\"android16-6.12\", \"android17-6.18\"]",
            &format!("[preset]\n{symbol}\n"),
        );
    }
    feature(
        &vendor,
        "oems/xiaomi/tests/sched/plat_base_harness",
        "[\"module\"]",
        b612,
        "[preset]\nLUNAR_SAMPLE_PLAT_BASE_HARNESS = \"m\"\n",
    );
    // Features that replace stock scheduler modules, and their test harnesses.
    for (name, module, symbol) in [
        (
            "oems/xiaomi/sched/task_tag",
            "task_attribute",
            "LUNAR_XIAOMI_TASK_TAG",
        ),
        (
            "oems/xiaomi/sched/task_hint",
            "mist",
            "LUNAR_XIAOMI_TASK_HINT",
        ),
        (
            "oems/xiaomi/sched/cpu_qos",
            "os_cpu_qi",
            "LUNAR_XIAOMI_CPU_QOS",
        ),
        (
            "oems/xiaomi/sched/cpu_qos_ext",
            "os_cpu_qs",
            "LUNAR_XIAOMI_CPU_QOS_EXT",
        ),
        (
            "oems/xiaomi/sched/perf_hint",
            "perf_helper",
            "LUNAR_XIAOMI_PERF_HINT",
        ),
        (
            "oems/xiaomi/sched/game_boost",
            "mi_game",
            "LUNAR_XIAOMI_GAME_BOOST",
        ),
        (
            "oems/xiaomi/sched/cam_boost",
            "mi_cam",
            "LUNAR_XIAOMI_CAM_BOOST",
        ),
    ] {
        // The rewrites that the 6.18 WALT module test profile builds also
        // support android17-6.18.
        let branches = if matches!(
            name,
            "oems/xiaomi/sched/task_hint"
                | "oems/xiaomi/sched/cpu_qos"
                | "oems/xiaomi/sched/cpu_qos_ext"
                | "oems/xiaomi/sched/game_boost"
        ) {
            "[\"android16-6.12\", \"android17-6.18\"]"
        } else {
            b612
        };
        feature(
            &vendor,
            name,
            "[\"builtin\", \"module\"]",
            branches,
            &format!("[stock]\nreplaces = [\"{module}\"]\n[preset]\n{symbol} = \"m\"\n"),
        );
    }
    // The task hint provider stub is built in alongside a built-in task hint (sched4e-builtin).
    feature(
        &vendor,
        "oems/xiaomi/tests/sched/task_hint_providers",
        "[\"builtin\", \"module\"]",
        b612,
        "[preset]\nLUNAR_SAMPLE_TASK_HINT_PROVIDERS = \"m\"\n",
    );
    for (name, symbol) in [
        (
            "oems/xiaomi/tests/sched/task_tag_harness",
            "LUNAR_SAMPLE_TASK_TAG_HARNESS",
        ),
        (
            "oems/xiaomi/tests/sched/task_hint_harness",
            "LUNAR_SAMPLE_TASK_HINT_HARNESS",
        ),
        (
            "oems/xiaomi/tests/sched/cpu_qos_harness",
            "LUNAR_SAMPLE_CPU_QOS_HARNESS",
        ),
        (
            "oems/xiaomi/tests/sched/perf_hint_harness",
            "LUNAR_SAMPLE_PERF_HINT_HARNESS",
        ),
        (
            "oems/xiaomi/tests/sched/game_boost_harness",
            "LUNAR_SAMPLE_GAME_BOOST_HARNESS",
        ),
        (
            "oems/xiaomi/tests/core/provider_stub_harness",
            "LUNAR_SAMPLE_PROVIDER_STUB_HARNESS",
        ),
    ] {
        feature(
            &vendor,
            name,
            "[\"module\"]",
            b612,
            &format!("[preset]\n{symbol} = \"m\"\n"),
        );
    }
    write(
        &vendor.join("blocklists/qcom-debug.toml"),
        "description = \"d\"\nmodules = [\"cameralog\", \"rdbg\"]\n",
    );
    // The unsafe key force_module_load: a key-only plugin and the marked
    // feature it selects.
    feature(
        &vendor,
        "core/force_module_load",
        "[\"builtin\"]",
        "[\"android14-6.1\"]",
        "[preset]\nMODULE_FORCE_LOAD = \"y\"\n[unsafe]\nkey = \"force_module_load\"\neffects = [\"module_versions_ignored\", \"module_signatures_invalid\"]\n",
    );
    write(
        &vendor.join("plugins/force-module-load/plugin.toml"),
        "schema = 1\nname = \"force-module-load\"\nversion = \"1.0.0\"\n\n[keys.\"unsafe.force_module_load\"]\ntype = \"bool\"\ndescription = \"d\"\nselects = [\"core/force_module_load\"]\nsuffix = \"forceload\"\neffects = [\"module_versions_ignored\", \"module_signatures_invalid\"]\nsince = \"1.0.0\"\n",
    );
    // The consumer of the module groups that lunar builds (aurora's on
    // android14-6.1): a blob directory that the module-swap plugin's
    // fixture fills, which its plan hook selects with those groups.
    feature(
        &vendor,
        "core/module_swap",
        "[\"builtin\"]",
        "[\"*\"]",
        "[preset]\nenable = true\n",
    );
    write(
        &vendor.join("core/module_swap/build.toml"),
        concat!(
            "object = [\n",
            "  { name = \"generated_blobs\", modinfo = \"none\", sources = [\"generated_blobs.S\"], when = \"enable\" },\n",
            "]\n\n[flags]\n",
            "generated = [\"blobs/\", \"generated_blobs.S\"]\n",
            "kbuild_extra = \"\"\"\n",
            "AFLAGS_generated_blobs.o := -DLUNAR_SWAP_BLOBS=$(srctree)/$(src)/blobs\n",
            "\"\"\"\n",
        ),
    );
    write(&vendor.join("core/module_swap/config.toml"), "[enable]\n");
    // Only the module-swap plugin selects it and writes its files.
    let swap_manifest = vendor.join("core/module_swap/manifest.toml");
    let text = fs::read_to_string(&swap_manifest).unwrap();
    write(
        &swap_manifest,
        &text.replacen("\n", "\nplugin = \"module-swap\"\n", 1),
    );
    copy_dir(
        &workspace().join("tests/fixtures/embed/module-swap"),
        &vendor.join("plugins/module-swap"),
    );
    // oems/xiaomi is a member vendor, so its hw/ is a hardware driver
    // directory.
    let manifest = |id: &str, namespace: &str, extra: &str| {
        format!(
            "schema = 1\nid = \"{id}\"\nname = \"{id}\"\nnamespace = \"{namespace}\"\nvisibility = \"private\"\nbranches = [\"*\"]\n{extra}license = {{ spdx = \"GPL-2.0-only\" }}\n"
        )
    };
    write(
        &vendor.join("vendor.toml"),
        &manifest(
            "lunar",
            "",
            "members = [\"oems/xiaomi\"]\nplugins = [\"plugins/force-module-load\", \"plugins/module-blocklist\", \"plugins/module-swap\"]\n",
        ),
    );
    // The vendor's module blocklist plugin (its fixture) reads the
    // [modules] tables and the block lists.
    copy_dir(
        &workspace().join("tests/fixtures/vendor-v2/plugins/module-blocklist"),
        &vendor.join("plugins/module-blocklist"),
    );
    write(
        &vendor.join("oems/xiaomi/vendor.toml"),
        &manifest("lunar-xiaomi", "oems/xiaomi", "requires = [\"lunar\"]\n"),
    );
    vendor
}

#[test]
fn resolved_profiles_list_their_features_in_order_plus_the_blocklist_feature() {
    if !bwrap_or_skip("resolved_profiles_list_their_features_in_order_plus_the_blocklist_feature") {
        return;
    }
    let project = Project::load(&fixture_project()).unwrap();
    // The fixture project keeps the ten profiles that the tests name (the project's own profiles
    // live in its repository, whose CI resolves every one of them): the four android14-6.1
    // profiles, the android16-6.12 and android17-6.18 GKI profiles, the popsicle daily profile,
    // the aurora daily-use test kernel and its debug_ext variant, and aurora-android17-6.18, which
    // builds the aurora 6.18 board files.
    assert_eq!(project.profiles.len(), 10);
    let dir = tmp("all");
    let vendor = vendor_tree(&dir);
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    let input = VendorInput::dir(vendor);
    let mut on_devices = Vec::new();
    for (name, profile) in &project.profiles {
        // A profile with a device takes its features from the board files,
        // whose option values this v1 fixture cannot take.
        if profile.device.is_some() {
            on_devices.push(name.as_str());
            continue;
        }
        let shown = show::resolve(&project, &home, name, &input).unwrap();
        // The fixture has oems/xiaomi/hw/, and the aurora test profiles select
        // its drivers. A profile without a device has no device or SoC layer to
        // move them to, so the layer check (a merge check) reports nothing.
        assert!(
            !shown.warnings.iter().any(|w| w.starts_with("E-HW-LAYER ")),
            "{name}: {:?}",
            shown.warnings
        );
        // The profiles write [defconfig]; a config array would be deprecated.
        assert!(profile.config.is_empty(), "{name}");
        let deprecated = shown
            .warnings
            .iter()
            .any(|w| w.starts_with("config.deprecated: "));
        assert_eq!(deprecated, !profile.config.is_empty(), "{name}");
        let ids: Vec<&str> = shown.features.iter().map(|f| f.id.as_str()).collect();
        let mut expected: Vec<&str> = profile.features.iter().map(|f| f.name.as_str()).collect();
        // Every profile but the android17-6.18 ones has the qcom-debug list,
        // so the module blocklist plugin adds the blocklist feature at the
        // front. The 6.18 profiles have no lists; the aurora one names
        // core/blocklist itself for its built-in replacements, and in the
        // others the plugin adds it only when a feature replaces stock
        // modules.
        let blocked = profile.source != "android17-6.18";
        let names_blocklist = profile.features.iter().any(|f| f.name == "core/blocklist");
        let auto_blocklist =
            !blocked && !names_blocklist && shown.features.iter().any(|f| f.id == "core/blocklist");
        let lists: Vec<toml::Value> = shown
            .keys
            .iter()
            .filter(|k| k.key == "modules.block_lists")
            .map(|k| k.value.to_toml())
            .collect();
        assert_eq!(lists.len(), 1, "{name}");
        assert_eq!(
            shown
                .keys
                .iter()
                .find(|k| k.key == "modules.block_lists")
                .unwrap()
                .plugin,
            "module-blocklist"
        );
        if blocked {
            assert_eq!(
                lists[0],
                toml::Value::Array(vec!["qcom-debug".into()]),
                "{name}"
            );
            expected.insert(0, "core/blocklist");
        } else {
            assert_eq!(lists[0], toml::Value::Array(Vec::new()), "{name}");
            if auto_blocklist {
                assert!(!shown.modules_not_loaded.is_empty(), "{name}");
                expected.insert(0, "core/blocklist");
            }
        }
        // The unsafe key's feature comes last, after the providers.
        let forced = name.ends_with("-forceload");
        let unsafe_keys: Vec<_> = shown
            .keys
            .iter()
            .filter(|k| k.key.starts_with("unsafe."))
            .collect();
        if forced {
            expected.push("core/force_module_load");
            assert_eq!(unsafe_keys.len(), 1, "{name}");
            assert_eq!(unsafe_keys[0].key, "unsafe.force_module_load");
            assert_eq!(unsafe_keys[0].plugin, "force-module-load");
        } else {
            assert!(unsafe_keys.is_empty(), "{name}");
        }
        assert_eq!(ids, expected, "{name}");
        let front = usize::from(blocked || auto_blocklist);
        let back = shown.features.len() - usize::from(forced);
        let profile_layer = &shown.features[front..back];
        // The plan hook's feature in front, the unsafe key's at the back.
        assert!(
            shown.features[..front]
                .iter()
                .all(|f| f.origin.layer == "plugin"),
            "{name}"
        );
        assert!(
            shown.features[back..]
                .iter()
                .all(|f| f.origin.layer == "key"),
            "{name}"
        );
        assert!(profile_layer.iter().all(|f| f.origin.layer == "profile"));
        for (feature, written) in profile_layer.iter().zip(&profile.features) {
            assert_eq!(feature.mode, written.mode, "{name}");
        }
        assert!(shown.device.is_none());
        let lines: Vec<&str> = shown.config.iter().map(|l| l.line.as_str()).collect();
        assert!(lines.contains(&"CONFIG_LUNAR_CORE_HOOKS=y"), "{name}");
        if blocked {
            assert!(shown.modules_not_loaded.contains(&"rdbg".to_string()));
            let names_line = shown
                .config
                .iter()
                .find(|l| l.line.starts_with("CONFIG_LUNAR_CORE_BLOCKLIST_NAMES="))
                .unwrap();
            // The names option is a line of the blocklist feature: the
            // configure hook of the plugin sets it.
            assert_eq!(
                names_line.line,
                format!(
                    "CONFIG_LUNAR_CORE_BLOCKLIST_NAMES=\"{}\"",
                    shown.modules_not_loaded.join(",")
                ),
                "{name}"
            );
        } else {
            // Only built-in replacements fill the kernel blocklist here.
            if name == "gki-android17-6.18-aurora-debugext" {
                // It builds plat_base in, replacing the stock plat_common module.
                assert_eq!(
                    shown.modules_not_loaded,
                    ["plat_common", "sched_walt"],
                    "{name}"
                );
            } else if names_blocklist {
                assert_eq!(shown.modules_not_loaded, ["sched_walt"], "{name}");
            } else if !auto_blocklist {
                assert!(shown.modules_not_loaded.is_empty(), "{name}");
            }
            assert_eq!(
                lines.iter().any(|l| l.contains("LUNAR_CORE_BLOCKLIST")),
                names_blocklist || auto_blocklist,
                "{name}: {lines:?}"
            );
        }
        assert_eq!(
            lines.contains(&"CONFIG_MODULE_FORCE_LOAD=y"),
            forced,
            "{name}"
        );
    }
    assert_eq!(on_devices, ["aurora-android17-6.18"]);
    // The scratch export is removed again.
    assert!(
        !fs::read_dir(home.root().join("work"))
            .unwrap()
            .any(|_| true)
    );
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn naming_the_device_keeps_the_resolved_features_and_reports_the_device_layer() {
    if !bwrap_or_skip("naming_the_device_keeps_the_resolved_features_and_reports_the_device_layer")
    {
        return;
    }
    let dir = tmp("device");
    let vendor = vendor_tree(&dir);
    let root = dir.join("project");
    write(
        &root.join("lunar.toml"),
        &fs::read_to_string(fixture_project().join("lunar.toml")).unwrap(),
    );
    // The lock holds the module groups the device layers select; trust.toml
    // gives the vendor's repository the `sandbox` level that its working
    // tree's hook plugins need.
    for file in ["toolchains.toml", "lunar.lock", "trust.toml"] {
        fs::copy(fixture_project().join(file), root.join(file)).unwrap();
    }
    for sub in ["sources", "profiles", "boards"] {
        copy_dir(&fixture_project().join(sub), &root.join(sub));
    }
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    let input = VendorInput::dir(vendor);
    for (device, stock, name) in [
        ("aurora", "OS3.0.305.0.WNACNXM", "gki-android14-6.1-xiaomi"),
        (
            "popsicle",
            "OS4.0.0.44.XPBCNXM",
            "gki-android16-6.12-xiaomi",
        ),
    ] {
        let before = show::resolve(&Project::load(&root).unwrap(), &home, name, &input).unwrap();
        let file = root.join(format!("profiles/{name}.toml"));
        let text = fs::read_to_string(&file).unwrap();
        let header = format!("name = \"{name}\"\n");
        assert!(
            text.contains(&header),
            "{header:?} not found in {}",
            file.display()
        );
        fs::write(
            &file,
            text.replacen(
                &header,
                &format!("{header}device = \"{device}\"\nstock = \"{stock}\"\n"),
                1,
            ),
        )
        .unwrap();
        let after = show::resolve(&Project::load(&root).unwrap(), &home, name, &input).unwrap();
        let ids = |shown: &show::ResolvedProfile| -> Vec<String> {
            shown.features.iter().map(|f| f.id.clone()).collect()
        };
        // The board layers write tables: the merge orders the features by
        // ID, and these have no relations that reorder them. The features
        // the plan hooks select stay first: the blocklist feature, and on
        // aurora's android14-6.1, whose device layer selects a module group
        // that lunar builds, the consumer of that group.
        let front: &[&str] = if device == "aurora" {
            &["core/blocklist", "core/module_swap"]
        } else {
            &["core/blocklist"]
        };
        let sorted = |mut list: Vec<String>| {
            list.sort();
            list
        };
        let mut by_id = sorted(ids(&before));
        by_id.retain(|id| !front.contains(&id.as_str()));
        by_id.splice(0..0, front.iter().map(ToString::to_string));
        assert_eq!(ids(&after), by_id, "{name}");
        let lines = |shown: &show::ResolvedProfile| -> Vec<String> {
            shown
                .config
                .iter()
                .map(|l| l.line.clone())
                .filter(|line| !line.contains("LUNAR_CORE_MODULE_SWAP"))
                .collect()
        };
        assert_eq!(sorted(lines(&after)), sorted(lines(&before)), "{name}");
        assert_eq!(after.device.as_ref().unwrap().device, device);
        // The first feature after the features the plan hooks select.
        assert_eq!(after.features[0].id, "core/blocklist");
        assert_eq!(after.features[front.len()].origin.layer, "device");
        assert_eq!(
            after.features[front.len()].origin.file,
            format!("boards/device/{device}/device.toml")
        );
        let lists = after
            .keys
            .iter()
            .find(|k| k.key == "modules.block_lists")
            .unwrap();
        assert_eq!(lists.layers[0].as_str(), "soc", "{name}");
    }
}

#[test]
fn only_a_layer_or_params_value_makes_a_cmdline_txt() {
    if !bwrap_or_skip("only_a_layer_or_params_value_makes_a_cmdline_txt") {
        return;
    }
    use lunar_core::build::profile_cmdline;
    let dir = tmp("cmdline");
    let vendor = vendor_tree(&dir);
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    let input = VendorInput::dir(vendor);
    // No profile without a device writes a command line, so none of them,
    // the 6 that package an AnyKernel3 zip among them, gets cmdline.txt or
    // a `cmdline` in build.json: their packages stay as they are.
    let project = Project::load(&fixture_project()).unwrap();
    let mut ak3 = 0;
    for (name, profile) in &project.profiles {
        if profile.device.is_some() {
            continue;
        }
        assert_eq!(
            profile_cmdline(&project, &home, name, &input).unwrap(),
            None,
            "{name}"
        );
        ak3 += usize::from(profile.ak3().is_some());
    }
    assert_eq!(ak3, 6);
    let root = dir.join("project");
    write(
        &root.join("lunar.toml"),
        &fs::read_to_string(fixture_project().join("lunar.toml")).unwrap(),
    );
    // The lock holds the module groups the device layers select; trust.toml
    // gives the vendor's repository the `sandbox` level that its working
    // tree's hook plugins need.
    for file in ["toolchains.toml", "lunar.lock", "trust.toml"] {
        fs::copy(fixture_project().join(file), root.join(file)).unwrap();
    }
    for sub in ["sources", "profiles", "boards"] {
        copy_dir(&fixture_project().join(sub), &root.join(sub));
    }
    let profile = |cmdline: &str| {
        write(
            &root.join("profiles/fixture-cmdline.toml"),
            &format!(
                "name = \"fixture-cmdline\"\nfeatures = [\"core/hooks\"]\nsource = \"android16-6.12\"\n\n[cmdline]\n{cmdline}"
            ),
        );
        Project::load(&root).unwrap()
    };
    let project = profile("quiet = true\n\"lunar.level\" = \"4\"\nmsg = \"two words\"\n");
    assert_eq!(
        profile_cmdline(&project, &home, "fixture-cmdline", &input)
            .unwrap()
            .as_deref(),
        Some("lunar.level=4 msg=\"two words\" quiet")
    );
    let project = profile("a = \"x;y\"\n");
    let err = profile_cmdline(&project, &home, "fixture-cmdline", &input).unwrap_err();
    let config = err
        .downcast_ref::<lunar_core::infra::error::ConfigError>()
        .unwrap();
    assert_eq!(config.details.code, Some("E-BOOT-CMDLINE"));
    assert!(
        format!("{err:#}").contains(
            "a=x;y from profiles/fixture-cmdline.toml cannot go into cmdline.txt: it has ';'"
        ),
        "{err:#}"
    );
}

#[test]
fn a_feature_marked_unsafe_comes_only_from_its_key() {
    if !bwrap_or_skip("a_feature_marked_unsafe_comes_only_from_its_key") {
        return;
    }
    let dir = tmp("unsafe-direct");
    let vendor = vendor_tree(&dir);
    let root = dir.join("project");
    write(
        &root.join("lunar.toml"),
        &fs::read_to_string(fixture_project().join("lunar.toml")).unwrap(),
    );
    // The lock holds the module groups the device layers select; trust.toml
    // gives the vendor's repository the `sandbox` level that its working
    // tree's hook plugins need.
    for file in ["toolchains.toml", "lunar.lock", "trust.toml"] {
        fs::copy(fixture_project().join(file), root.join(file)).unwrap();
    }
    for sub in ["sources", "profiles", "boards"] {
        copy_dir(&fixture_project().join(sub), &root.join(sub));
    }
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    let input = VendorInput::dir(vendor.clone());
    // One profile per case, each on its own file.
    let resolve = |name: &str, body: &str| {
        write(
            &root.join(format!("profiles/{name}.toml")),
            &format!("name = \"{name}\"\n{body}"),
        );
        let project = Project::load(&root).unwrap();
        show::resolve(&project, &home, name, &input)
            .map(|shown| shown.features.into_iter().map(|f| f.id).collect::<Vec<_>>())
            .map_err(|err| format!("{err:#}"))
    };
    let base = "source = \"android14-6.1\"\nfeatures = [\"core/hooks\"";
    // The key selects the feature, last.
    let ids = resolve(
        "fixture-key",
        &format!("{base}]\n[unsafe]\nforce_module_load = true\n"),
    )
    .unwrap();
    assert_eq!(ids, ["core/hooks", "core/force_module_load"]);
    // Naming it directly does not.
    let err = resolve(
        "fixture-direct",
        &format!("{base}, \"core/force_module_load\"]\n"),
    )
    .unwrap_err();
    assert!(
        err.contains("E-UNSAFE-DIRECT")
            && err.contains("selects feature core/force_module_load directly"),
        "{err}"
    );
    // Nor does another feature's requires, even with the key on.
    feature(
        &vendor,
        "core/needs_force",
        "[\"builtin\"]",
        "[\"android14-6.1\"]",
        "requires = [\"core/force_module_load\"]\n",
    );
    let err = resolve(
        "fixture-requires",
        &format!("{base}, \"core/needs_force\"]\n[unsafe]\nforce_module_load = true\n"),
    )
    .unwrap_err();
    assert!(
        err.contains("E-UNSAFE-DIRECT")
            && err.contains("relations.requires entry core/force_module_load"),
        "{err}"
    );
    fs::remove_dir_all(vendor.join("core/needs_force")).unwrap();
    // A branch the selected feature does not support fails before any build.
    let err = resolve(
        "fixture-branch",
        "source = \"android16-6.12\"\nfeatures = [\"core/hooks\"]\n[unsafe]\nforce_module_load = true\n",
    )
    .unwrap_err();
    assert!(
        err.contains("core/force_module_load") && err.contains("android16-6.12"),
        "{err}"
    );
    // A feature that a plugin's plan hook selects needs its key too.
    let manifest = vendor.join("core/blocklist/manifest.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        format!(
            "{text}[unsafe]\nkey = \"force_module_load\"\neffects = [\"module_versions_ignored\"]\n"
        ),
    )
    .unwrap();
    let err = resolve(
        "fixture-provider",
        &format!("{base}]\n[modules]\nblock = [\"cameralog\"]\n"),
    )
    .unwrap_err();
    assert!(
        err.contains("E-UNSAFE-DIRECT")
            && err.contains("plugin module-blocklist")
            && err.contains("it selects core/blocklist, which only the unsafe key"),
        "{err}"
    );
}

#[test]
fn a_feature_that_names_a_plugin_comes_only_from_that_plugin() {
    if !bwrap_or_skip("a_feature_that_names_a_plugin_comes_only_from_that_plugin") {
        return;
    }
    let dir = tmp("plugin-direct");
    let vendor = vendor_tree(&dir);
    let root = dir.join("project");
    write(
        &root.join("lunar.toml"),
        &fs::read_to_string(fixture_project().join("lunar.toml")).unwrap(),
    );
    for file in ["toolchains.toml", "lunar.lock", "trust.toml"] {
        fs::copy(fixture_project().join(file), root.join(file)).unwrap();
    }
    for sub in ["sources", "profiles", "boards"] {
        copy_dir(&fixture_project().join(sub), &root.join(sub));
    }
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    let input = VendorInput::dir(vendor.clone());
    let resolve = |name: &str, body: &str| {
        write(
            &root.join(format!("profiles/{name}.toml")),
            &format!("name = \"{name}\"\n{body}"),
        );
        let project = Project::load(&root).unwrap();
        show::resolve(&project, &home, name, &input)
            .map(|shown| shown.features.into_iter().map(|f| f.id).collect::<Vec<_>>())
            .map_err(|err| format!("{err:#}"))
    };
    // core/blocklist names the plugin module-blocklist. A profile that
    // names it fails at its line.
    let err = resolve(
        "direct-profile",
        "source = \"android14-6.1\"\nfeatures = [\n  \"core/hooks\",\n  \"core/blocklist\",\n]\n",
    )
    .unwrap_err();
    assert!(
        err.contains("E-PLUGIN-DIRECT error profiles/direct-profile.toml:5 ")
            && err.contains(
                "profile direct-profile names feature core/blocklist, which names plugin module-blocklist: remove the line; plugin module-blocklist selects it"
            ),
        "{err}"
    );
    // A board layer that names it fails at the line of the board file.
    let board = root.join("boards/device/aurora/device.toml");
    let text = fs::read_to_string(&board).unwrap();
    let hooks_entry = "    \"core/hooks\" = {},\n";
    let at = text.find(hooks_entry).unwrap() + hooks_entry.len();
    let line = text[..at].lines().count() + 1;
    fs::write(
        &board,
        format!(
            "{}    \"core/blocklist\" = {{}},\n{}",
            &text[..at],
            &text[at..]
        ),
    )
    .unwrap();
    let err = resolve(
        "direct-board",
        "device = \"aurora\"\nstock = \"OS3.0.305.0.WNACNXM\"\nsource = \"android14-6.1\"\n",
    )
    .unwrap_err();
    assert!(
        err.contains(&format!(
            "E-PLUGIN-DIRECT error boards/device/aurora/device.toml:{line} "
        )) && err.contains("names feature core/blocklist, which names plugin module-blocklist"),
        "{err}"
    );
    assert!(!err.contains("profiles/direct-board.toml"), "{err}");
    // A profile that excludes it again does not undo the board's line.
    let err = resolve(
        "direct-board-excluded",
        "device = \"aurora\"\nstock = \"OS3.0.305.0.WNACNXM\"\nsource = \"android14-6.1\"\nexclude = [\"core/blocklist\"]\n",
    )
    .unwrap_err();
    assert!(
        err.contains(&format!(
            "E-PLUGIN-DIRECT error boards/device/aurora/device.toml:{line} "
        )) && err.contains(
            "profile direct-board-excluded names feature core/blocklist, which names plugin module-blocklist"
        ),
        "{err}"
    );
    fs::write(&board, &text).unwrap();
    // A profile of the extends chain that names it fails at its line, also
    // when a later profile excludes it.
    write(
        &root.join("profiles/direct-base.toml"),
        "name = \"direct-base\"\nsource = \"android14-6.1\"\nfeatures = [\n  \"core/hooks\",\n  \"core/blocklist\",\n]\n",
    );
    let err = resolve(
        "direct-child",
        "extends = \"direct-base\"\nexclude = [\"core/blocklist\"]\n",
    )
    .unwrap_err();
    assert!(
        err.contains("E-PLUGIN-DIRECT error profiles/direct-base.toml:5 ")
            && err.contains(
                "profile direct-child names feature core/blocklist, which names plugin module-blocklist"
            ),
        "{err}"
    );
    fs::remove_file(root.join("profiles/direct-base.toml")).unwrap();
    fs::remove_file(root.join("profiles/direct-child.toml")).unwrap();
    // The same when the excluded feature was the only one: the profile
    // that is left selects nothing, and the line still fails.
    write(
        &root.join("profiles/direct-only.toml"),
        "name = \"direct-only\"\nsource = \"android14-6.1\"\nfeatures = [\n  \"core/blocklist\",\n]\n",
    );
    let err = resolve(
        "direct-only-child",
        "extends = \"direct-only\"\nexclude = [\"core/blocklist\"]\n",
    )
    .unwrap_err();
    assert!(
        err.contains("E-PLUGIN-DIRECT error profiles/direct-only.toml:4 ")
            && err.contains(
                "profile direct-only-child names feature core/blocklist, which names plugin module-blocklist"
            ),
        "{err}"
    );
    fs::remove_file(root.join("profiles/direct-only.toml")).unwrap();
    fs::remove_file(root.join("profiles/direct-only-child.toml")).unwrap();
    // A relation may name it: requires only checks that the plugin
    // selected it.
    feature(
        &vendor,
        "x/needs",
        "[\"builtin\"]",
        "[\"*\"]",
        "requires = [\"core/blocklist\"]\n",
    );
    let ids = resolve(
        "direct-requires",
        "source = \"android14-6.1\"\nfeatures = [\"core/hooks\", \"x/needs\"]\n[modules]\nblock = [\"rdbg\"]\n",
    )
    .unwrap();
    assert!(
        ids.iter().any(|id| id == "core/blocklist") && ids.iter().any(|id| id == "x/needs"),
        "{ids:?}"
    );
}

#[test]
fn working_tree_hooks_run_only_at_the_plugins_level_that_trust_gives_the_vendor() {
    if !bwrap_or_skip(
        "working_tree_hooks_run_only_at_the_plugins_level_that_trust_gives_the_vendor",
    ) {
        return;
    }
    let dir = tmp("trust-level");
    let vendor = vendor_tree(&dir);
    let root = dir.join("project");
    copy_dir(&fixture_project(), &root);
    let trust = fs::read_to_string(root.join("trust.toml")).unwrap();
    let sandbox = "    plugins = \"sandbox\",\n";
    assert!(trust.contains(sandbox), "{trust}");
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    let input = VendorInput::dir(vendor);
    let name = "gki-android14-6.1";
    // At `none` (no level) the module blocklist plugin of the working tree
    // does not run.
    fs::write(root.join("trust.toml"), trust.replace(sandbox, "")).unwrap();
    let err = show::resolve(&Project::load(&root).unwrap(), &home, name, &input).unwrap_err();
    let report = lunar_core::infra::error::error_report(&err);
    assert_eq!(
        lunar_core::infra::error::explicit_code(&err),
        Some("plugin.not_locked"),
        "{err:#}"
    );
    let text = format!("{err:#}");
    assert!(text.contains("module-blocklist"), "{text}");
    assert!(text.contains("vendor working tree"), "{text}");
    assert!(
        report.hint.as_deref().unwrap_or_default().contains(
            "lunar trust add 'github.com/Lunation-Studio/lunarkernel_vendor_oss' --plugins sandbox"
        ),
        "{report:?}"
    );
    assert_eq!(report.next, ["lunar trust list"]);
    // At `sandbox` it runs and selects the blocklist feature.
    fs::write(root.join("trust.toml"), &trust).unwrap();
    let shown = show::resolve(&Project::load(&root).unwrap(), &home, name, &input).unwrap();
    assert_eq!(shown.features[0].id, "core/blocklist");
}

#[test]
fn a_working_tree_hook_plugin_behind_a_link_does_not_run() {
    let dir = tmp("plugin-link");
    let vendor = vendor_tree(&dir);
    let plugin_dir = vendor.join("plugins/module-blocklist");
    // The plugin directory is a link to a directory outside the tree.
    let outside = dir.join("outside/module-blocklist");
    fs::create_dir_all(outside.parent().unwrap()).unwrap();
    fs::rename(&plugin_dir, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &plugin_dir).unwrap();
    let root = dir.join("project");
    copy_dir(&fixture_project(), &root);
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    let input = VendorInput::dir(vendor);
    let name = "gki-android14-6.1";
    let assert_not_locked = || {
        let err = show::resolve(&Project::load(&root).unwrap(), &home, name, &input).unwrap_err();
        assert_eq!(
            lunar_core::infra::error::explicit_code(&err),
            Some("plugin.not_locked"),
            "{err:#}"
        );
        let text = format!("{err:#}");
        assert!(
            text.contains("plugins/module-blocklist/plugin.toml:"),
            "{text}"
        );
        assert!(text.contains("never through a link"), "{text}");
    };
    assert_not_locked();

    fs::remove_file(&plugin_dir).unwrap();
    fs::rename(&outside, &plugin_dir).unwrap();
    let manifest = plugin_dir.join("plugin.toml");
    let malformed = outside.with_extension("toml");
    write(&malformed, "[\n");
    fs::remove_file(&manifest).unwrap();
    std::os::unix::fs::symlink(&malformed, &manifest).unwrap();
    assert_not_locked();

    let profile_file = root.join(format!("profiles/{name}.toml"));
    let mut profile: toml::Table = fs::read_to_string(&profile_file).unwrap().parse().unwrap();
    assert!(profile.remove("modules").is_some());
    write(&profile_file, &toml::to_string(&profile).unwrap());
    assert_not_locked();
}
