// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use lunar_core::config::{Container, Engine, StorageDriver};
use lunar_core::infra::container::{self, Podman, image_reference, image_tag};
use lunar_core::infra::home::{self, Home};
use lunar_core::infra::runner::{
    ComponentRoot, HOST_TOOLS, Mounts, container_binds, container_path, container_view, host_path,
    host_view, normalized_env, plan_hostbin, podman_run_args, write_hostbin,
};

fn tmp(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("runner-tests")
        .join(name);
    if dir.exists() {
        home::remove_tree(&dir).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_tool(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "#!/bin/sh\n").unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn toolchain_tree(root: &Path) -> Vec<(String, PathBuf)> {
    for tool in ["clang", "ld.lld"] {
        make_tool(&root.join("clang/bin").join(tool));
    }
    for tool in ["make", "m4", "flex", "bison", "openssl"] {
        make_tool(&root.join("build-tools/bin").join(tool));
    }
    make_tool(&root.join("kernel-build-tools/bin/pahole"));
    make_tool(&root.join("kernel-build-tools/bin/lz4"));
    fs::create_dir_all(root.join("host-sysroot/lib")).unwrap();
    ["clang", "build-tools", "kernel-build-tools", "host-sysroot"]
        .iter()
        .map(|name| (name.to_string(), root.join(name)))
        .collect()
}

fn mounts(root: &Path) -> Mounts {
    let toolchains = toolchain_tree(&root.join("toolchains"));
    Mounts {
        src: root.join("src"),
        out: root.join("out"),
        toolchains,
        ccache: Some(root.join("ccache")),
        modules: None,
        home: root.join("home"),
        tmp: root.join("tmp"),
    }
}

fn s(value: &str) -> String {
    value.to_string()
}

#[test]
fn image_tag_follows_the_containerfile_hash() {
    let tag = image_tag(b"FROM scratch\n");
    assert_eq!(tag.len(), 12);
    assert!(tag.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(tag, image_tag(b"FROM scratch\n"));
    assert_ne!(tag, image_tag(b"FROM scratch\nRUN true\n"));
    assert_eq!(
        image_reference("lunar-build-env", b"FROM scratch\n"),
        format!("localhost/lunar-build-env:{tag}")
    );
}

#[test]
fn image_tag_is_the_prefix_of_the_sha256() {
    assert_eq!(image_tag(b""), "e3b0c44298fc");
    assert_eq!(image_tag(b"abc"), "ba7816bf8f01");
}

#[test]
fn the_compiled_in_containerfile_is_pinned_by_digest() {
    let dir = tmp("containerfile");
    let spec = container::load_image(&Home::new(&dir), "lunar-build-env").unwrap();
    assert!(!spec.containerfile.exists(), "written only by a build");
    assert_eq!(spec.containerfile, dir.join("container/Containerfile"));
    assert_eq!(spec.context, dir.join("container"));
    let text = lunar_core::tool::template::CONTAINERFILE;
    let from = text.lines().find(|l| l.starts_with("FROM ")).unwrap();
    assert!(
        from.starts_with("FROM docker.io/library/debian:") && from.contains("-slim@sha256:"),
        "{from}"
    );
    assert!(text.contains("--no-install-recommends"));
    assert!(text.contains("rm -rf /var/lib/apt/lists/*"));
    assert_eq!(
        spec.reference,
        format!("localhost/lunar-build-env:{}", image_tag(text.as_bytes()))
    );
    assert_eq!(spec.tag.len(), 12);
}

#[test]
fn docker_engine_is_not_supported_yet() {
    let err = container::resolve_engine(Engine::Docker).unwrap_err();
    assert!(err.chain().any(|c| c.is::<lunar_core::ConfigError>()));
    assert!(err.to_string().contains("not supported yet"), "{err}");
}

#[test]
fn podman_state_stays_inside_lunar_home() {
    let dir = tmp("podman-home");
    let home = Home::new(&dir);
    let podman = Podman::new(&home, StorageDriver::Vfs).unwrap();
    let args: Vec<String> = podman
        .global_args()
        .into_iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let value_of = |flag: &str| -> String {
        let at = args.iter().position(|a| a == flag).unwrap();
        args[at + 1].clone()
    };
    assert_eq!(
        value_of("--root"),
        dir.join("podman/storage").to_string_lossy()
    );
    assert_eq!(
        value_of("--runroot"),
        dir.join("podman/run").to_string_lossy()
    );
    assert_eq!(
        value_of("--tmpdir"),
        dir.join("podman/tmp").to_string_lossy()
    );
    assert_eq!(value_of("--storage-driver"), "vfs");
    assert_eq!(value_of("--events-backend"), "file");
    assert_eq!(value_of("--cgroup-manager"), "cgroupfs");
    assert_eq!(
        value_of("--runtime-flag"),
        format!("root={}", dir.join("podman/run/runc").display())
    );

    let env: std::collections::BTreeMap<_, _> = podman.env().into_iter().collect();
    for key in [
        "CONTAINERS_CONF",
        "CONTAINERS_STORAGE_CONF",
        "CONTAINERS_REGISTRIES_CONF",
        "TMPDIR",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_CONFIG_HOME",
    ] {
        assert!(
            Path::new(&env[key]).starts_with(&dir),
            "{key} = {:?}",
            env[key]
        );
    }

    podman.prepare().unwrap();
    let storage = fs::read_to_string(dir.join("podman/conf/storage.conf")).unwrap();
    assert!(storage.contains("driver = \"vfs\""), "{storage}");
    assert!(storage.contains(&dir.join("podman/storage").display().to_string()));
    let containers = fs::read_to_string(dir.join("podman/conf/containers.conf")).unwrap();
    assert!(containers.contains("events_logger = \"file\""));
    toml::from_str::<toml::Value>(&containers).unwrap();
    toml::from_str::<toml::Value>(&storage).unwrap();
}

#[test]
fn podman_build_runs_with_host_network_and_the_pinned_containerfile() {
    let dir = tmp("podman-build");
    let podman = Podman::new(&Home::new(&dir), StorageDriver::Overlay).unwrap();
    let spec = container::load_image(&Home::new(&dir), "lunar-build-env").unwrap();
    let args: Vec<String> = podman
        .build_args(&spec)
        .into_iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args[0], "build");
    assert!(args.contains(&s("--network=host")));
    assert!(args.contains(&spec.reference));
    assert!(args.contains(&spec.containerfile.display().to_string()));
    assert_eq!(args.last().unwrap(), &spec.context.display().to_string());
}

#[test]
fn container_view_uses_fixed_paths() {
    let dir = tmp("container-view");
    let mounts = mounts(&dir);
    let view = container_view(&mounts);
    assert_eq!(view.src, Path::new("/lunar/src"));
    assert_eq!(view.out, Path::new("/lunar/out"));
    assert_eq!(view.ccache.as_deref(), Some(Path::new("/lunar/ccache")));
    assert_eq!(view.home, Path::new("/lunar/home"));
    assert_eq!(view.tmp, Path::new("/lunar/tmp"));
    assert_eq!(
        view.toolchain("clang"),
        Some(Path::new("/lunar/toolchains/clang"))
    );
    assert_eq!(view.toolchain("rust"), None);
    assert_eq!(
        view.path_dirs,
        vec![PathBuf::from("/lunar/toolchains/clang/bin")]
    );
    assert_eq!(
        container_path(&view),
        "/lunar/toolchains/clang/bin:/lunar/hostbin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
    );
}

#[test]
fn modules_directory_is_mounted_read_write_when_present() {
    let dir = tmp("modules-bind");
    let mut mounts = mounts(&dir);
    let plain = container_binds(&mounts, &container_view(&mounts), &dir.join("hostbin"));
    assert!(plain.iter().all(|b| b.view != Path::new("/lunar/mod")));
    mounts.modules = Some(dir.join("mod"));
    let view = container_view(&mounts);
    assert_eq!(view.modules.as_deref(), Some(Path::new("/lunar/mod")));
    let binds = container_binds(&mounts, &view, &dir.join("hostbin"));
    let bind = binds
        .iter()
        .find(|b| b.view == Path::new("/lunar/mod"))
        .unwrap();
    assert_eq!(bind.host, dir.join("mod"));
    assert!(!bind.read_only);
}

#[test]
fn podman_run_args_assemble_flags_mounts_env_and_network() {
    let dir = tmp("run-args");
    let mounts = mounts(&dir);
    let view = container_view(&mounts);
    let hostbin = dir.join("hostbin/abc");
    let binds = container_binds(&mounts, &view, &hostbin);
    let env = normalized_env(
        &view,
        &container_path(&view),
        &[(s("KBUILD_BUILD_USER"), s("lunar"))],
    )
    .unwrap();
    let argv = vec![s("make"), s("-C"), s("/lunar/src"), s("Image")];
    let args = podman_run_args(
        "localhost/lunar-build-env:abc",
        &binds,
        Path::new("/lunar/out"),
        &env,
        false,
        &argv,
    )
    .unwrap();

    assert_eq!(args[0], "run");
    for flag in [
        "--rm",
        "--pull=never",
        "--userns=keep-id",
        "--network=none",
        "--log-driver=none",
    ] {
        assert!(args.contains(&s(flag)), "missing {flag}: {args:?}");
    }
    assert!(!args.contains(&s("--network=host")));
    let at = args.iter().position(|a| a == "--security-opt").unwrap();
    assert_eq!(args[at + 1], "label=disable");
    let at = args.iter().position(|a| a == "--workdir").unwrap();
    assert_eq!(args[at + 1], "/lunar/out");

    let volumes: Vec<&String> = args
        .iter()
        .enumerate()
        .filter(|(_, a)| *a == "--volume")
        .map(|(i, _)| &args[i + 1])
        .collect();
    let expect =
        |host: PathBuf, view: &str, mode: &str| format!("{}:{view}:{mode}", host.display());
    assert_eq!(
        volumes,
        vec![
            &expect(dir.join("src"), "/lunar/src", "ro"),
            &expect(dir.join("out"), "/lunar/out", "rw"),
            &expect(
                dir.join("toolchains/clang"),
                "/lunar/toolchains/clang",
                "ro"
            ),
            &expect(
                dir.join("toolchains/build-tools"),
                "/lunar/toolchains/build-tools",
                "ro"
            ),
            &expect(
                dir.join("toolchains/kernel-build-tools"),
                "/lunar/toolchains/kernel-build-tools",
                "ro"
            ),
            &expect(
                dir.join("toolchains/host-sysroot"),
                "/lunar/toolchains/host-sysroot",
                "ro"
            ),
            &expect(dir.join("ccache"), "/lunar/ccache", "rw"),
            &expect(dir.join("home"), "/lunar/home", "rw"),
            &expect(dir.join("tmp"), "/lunar/tmp", "rw"),
            &expect(hostbin.clone(), "/lunar/hostbin", "ro"),
        ]
    );

    let env_args: Vec<&String> = args
        .iter()
        .enumerate()
        .filter(|(_, a)| *a == "--env")
        .map(|(i, _)| &args[i + 1])
        .collect();
    for wanted in [
        "TZ=UTC",
        "LANG=C.UTF-8",
        "LC_ALL=C.UTF-8",
        "HOME=/lunar/home",
        "TMPDIR=/lunar/tmp",
        "KBUILD_BUILD_USER=lunar",
    ] {
        assert!(env_args.iter().any(|e| *e == wanted), "missing {wanted}");
    }
    assert!(!env_args.iter().any(|e| e.starts_with("BUILD_NUMBER")));

    let image_at = args
        .iter()
        .position(|a| a == "localhost/lunar-build-env:abc")
        .unwrap();
    assert_eq!(&args[image_at + 1..], argv.as_slice());

    let online =
        podman_run_args("img", &binds, Path::new("/lunar/out"), &env, true, &argv).unwrap();
    assert!(online.contains(&s("--network=host")));
    assert!(!online.contains(&s("--network=none")));
}

#[test]
fn podman_run_args_reject_unmountable_paths() {
    let dir = tmp("run-args-colon");
    let mut mounts = mounts(&dir);
    mounts.src = dir.join("a:b");
    let view = container_view(&mounts);
    let binds = container_binds(&mounts, &view, &dir.join("hostbin"));
    let err = podman_run_args(
        "img",
        &binds,
        Path::new("/lunar/out"),
        &[],
        false,
        &[s("true")],
    )
    .unwrap_err();
    assert!(err.to_string().contains("':'"), "{err}");
}

#[test]
fn normalized_env_is_fixed_and_refuses_build_number() {
    let dir = tmp("env");
    let mounts = mounts(&dir);
    let view = host_view(&mounts, &dir.join("hostbin/x"));
    let env = normalized_env(&view, &host_path(&view), &[(s("KCFLAGS"), s("-O2"))]).unwrap();
    let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
    assert_eq!(get("TZ").as_deref(), Some("UTC"));
    assert_eq!(get("LANG").as_deref(), Some("C.UTF-8"));
    assert_eq!(get("LC_ALL").as_deref(), Some("C.UTF-8"));
    assert_eq!(get("HOME"), Some(dir.join("home").display().to_string()));
    assert_eq!(get("TMPDIR"), Some(dir.join("tmp").display().to_string()));
    assert_eq!(get("KCFLAGS").as_deref(), Some("-O2"));
    assert_eq!(get("BUILD_NUMBER"), None);
    let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        keys,
        vec!["HOME", "KCFLAGS", "LANG", "LC_ALL", "PATH", "TMPDIR", "TZ"]
    );

    let err = normalized_env(&view, "/x", &[(s("BUILD_NUMBER"), s("1"))]).unwrap_err();
    assert!(err.to_string().contains("BUILD_NUMBER"), "{err}");
    let err = normalized_env(&view, "/x", &[(s("PATH"), s("/bin"))]).unwrap_err();
    assert!(err.to_string().contains("PATH"), "{err}");
    assert!(normalized_env(&view, "/x", &[(s("A=B"), s("1"))]).is_err());
}

#[test]
fn host_path_lists_toolchain_bins_then_hostbin_only() {
    let dir = tmp("host-path");
    let mounts = mounts(&dir);
    let hostbin = dir.join("hostbin/x");
    let view = host_view(&mounts, &hostbin);
    assert_eq!(
        host_path(&view),
        format!(
            "{}:{}",
            dir.join("toolchains/clang/bin").display(),
            hostbin.display()
        )
    );
    assert_eq!(view.src, mounts.src);
    assert_eq!(
        view.toolchain("clang"),
        Some(mounts.toolchains[0].1.as_path())
    );
}

fn executable_in(files: &[PathBuf]) -> impl Fn(&Path) -> bool + '_ {
    move |path| files.iter().any(|f| f == path)
}

#[test]
fn hostbin_prefers_component_tools_and_falls_back_to_the_host() {
    let host_dirs = vec![PathBuf::from("/h/usr/bin"), PathBuf::from("/h/bin")];
    let mut existing = vec![
        PathBuf::from("/tc/bt/bin/make"),
        PathBuf::from("/tc/bt/bin/m4"),
        PathBuf::from("/tc/bt/bin/flex"),
        PathBuf::from("/tc/kbt/bin/pahole"),
    ];
    for tool in HOST_TOOLS {
        existing.push(PathBuf::from("/h/usr/bin").join(tool));
    }
    existing.retain(|p| p != Path::new("/h/usr/bin/zstd"));
    existing.push(PathBuf::from("/h/bin/zstd"));
    existing.push(PathBuf::from("/h/usr/bin/make"));
    existing.push(PathBuf::from("/h/usr/bin/pahole"));
    existing.retain(|p| p != Path::new("/h/usr/bin/lz4"));

    let roots = vec![
        ComponentRoot {
            name: s("build-tools"),
            host: PathBuf::from("/tc/bt"),
            view: PathBuf::from("/tc/bt"),
        },
        ComponentRoot {
            name: s("kernel-build-tools"),
            host: PathBuf::from("/tc/kbt"),
            view: PathBuf::from("/tc/kbt"),
        },
    ];
    let plan = plan_hostbin(&roots, Some(&host_dirs), &executable_in(&existing));
    let link = |name: &str| plan.links.iter().find(|l| l.name == name).unwrap();

    assert_eq!(link("make").target, Path::new("/tc/bt/bin/make"));
    assert_eq!(link("make").origin, "build-tools");
    assert_eq!(link("m4").origin, "build-tools");
    assert_eq!(link("flex").origin, "build-tools");
    assert_eq!(link("pahole").target, Path::new("/tc/kbt/bin/pahole"));
    assert_eq!(link("bison").target, Path::new("/h/usr/bin/bison"));
    assert_eq!(link("bison").origin, "host");
    assert_eq!(link("zstd").target, Path::new("/h/bin/zstd"));
    assert_eq!(plan.missing, vec![s("lz4")]);
    let names: Vec<&str> = plan.links.iter().map(|l| l.name.as_str()).collect();
    let mut sorted = names.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(names, sorted);
    for tool in [
        "sh", "bash", "perl", "python3", "bc", "cpio", "xz", "gzip", "git", "ccache", "awk", "sed",
        "grep", "find", "sort", "xargs", "tar",
    ] {
        assert!(names.contains(&tool), "{tool} is not in the whitelist");
    }
}

#[test]
fn hostbin_without_host_search_links_only_component_tools() {
    let existing = vec![
        PathBuf::from("/tc/bt/bin/make"),
        PathBuf::from("/tc/bt/bin/m4"),
        PathBuf::from("/tc/kbt/bin/pahole"),
    ];
    let roots = vec![
        ComponentRoot {
            name: s("build-tools"),
            host: PathBuf::from("/tc/bt"),
            view: PathBuf::from("/lunar/toolchains/build-tools"),
        },
        ComponentRoot {
            name: s("kernel-build-tools"),
            host: PathBuf::from("/tc/kbt"),
            view: PathBuf::from("/lunar/toolchains/kernel-build-tools"),
        },
    ];
    let plan = plan_hostbin(&roots, None, &executable_in(&existing));
    let pairs: Vec<(String, PathBuf)> = plan
        .links
        .iter()
        .map(|l| (l.name.clone(), l.target.clone()))
        .collect();
    assert_eq!(
        pairs,
        vec![
            (
                s("m4"),
                PathBuf::from("/lunar/toolchains/build-tools/bin/m4")
            ),
            (
                s("make"),
                PathBuf::from("/lunar/toolchains/build-tools/bin/make")
            ),
            (
                s("pahole"),
                PathBuf::from("/lunar/toolchains/kernel-build-tools/bin/pahole")
            ),
        ]
    );
    assert_eq!(plan.missing, vec![s("flex")]);
}

#[test]
fn hostbin_directory_is_content_addressed_and_idempotent() {
    let dir = tmp("hostbin-write");
    let home = Home::new(&dir);
    let roots = vec![ComponentRoot {
        name: s("build-tools"),
        host: PathBuf::from("/tc/bt"),
        view: PathBuf::from("/lunar/toolchains/build-tools"),
    }];
    let plan = plan_hostbin(&roots, None, &|p: &Path| p == Path::new("/tc/bt/bin/make"));
    let first = write_hostbin(&home, &plan).unwrap();
    assert_eq!(first, dir.join("hostbin").join(plan.digest()));
    assert_eq!(
        fs::read_link(first.join("make")).unwrap(),
        Path::new("/lunar/toolchains/build-tools/bin/make")
    );
    let second = write_hostbin(&home, &plan).unwrap();
    assert_eq!(first, second);

    let other = plan_hostbin(&roots, None, &|_: &Path| false);
    assert_ne!(other.digest(), plan.digest());
    let third = write_hostbin(&home, &other).unwrap();
    assert!(third.is_dir());
    assert_eq!(fs::read_dir(&third).unwrap().count(), 0);
    let leftovers: Vec<_> = fs::read_dir(dir.join("hostbin"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
        .collect();
    assert!(leftovers.is_empty());
}

#[test]
fn container_config_type_is_exported() {
    let config = Container {
        engine: Engine::Auto,
        image: s("lunar-build-env"),
        storage_driver: StorageDriver::default(),
    };
    assert_eq!(config.storage_driver, StorageDriver::Overlay);
}

#[test]
fn exec_streams_to_the_log_and_captures_stdout() {
    use lunar_core::infra::exec::{self, Stream};
    use std::process::Command;

    let dir = tmp("exec");
    let log = dir.join("logs/run.log");
    let mut command = Command::new("sh");
    command.args(["-c", "echo out; echo err >&2; exit 3"]);
    let executed = exec::run(
        command,
        Stream {
            log: Some(&log),
            tee: false,
            capture: true,
        },
    )
    .unwrap();
    assert_eq!(executed.exit_code, Some(3));
    assert!(!executed.success());
    assert_eq!(executed.stdout, "out\n");
    let logged = fs::read_to_string(&log).unwrap();
    assert!(
        logged.contains("out\n") && logged.contains("err\n"),
        "{logged}"
    );
}

#[test]
fn check_output_is_parsed_and_judged_per_runner() {
    use lunar_core::infra::doctor::CheckLevel;
    use lunar_core::infra::runner::RunnerKind;
    use lunar_core::infra::runner_check::{Expected, evaluate, parse};

    let stdout = "noise\nK\tuid\tok\t1000\nK\tgid\tok\t1000\nK\tclang\tok\t/lunar/x: clang 17\nK\tmake\tfail\tnot found in PATH\nK\tsrc_write\treadonly\t\nK\tout_write\tok\twritable\nK\tnet_dns\tblocked\t\nK\tnet_http\treachable\t\nK\thome\tok\t/lunar/home\nK\ttmpdir\tok\t/lunar/tmp\nK\tbuild_number\tok\tunset\n";
    let values = parse(stdout);
    assert_eq!(values["clang"].1, "/lunar/x: clang 17");
    assert_eq!(values["src_write"], (s("readonly"), String::new()));
    let expected = Expected {
        uid: s("1000"),
        gid: s("1001"),
        home: s("/lunar/home"),
        tmp: s("/lunar/tmp"),
    };
    let checks = evaluate(RunnerKind::Container, &values, &expected);
    let status = |name: &str| checks.iter().find(|c| c.name == name).unwrap().status;
    assert_eq!(status("id -u"), CheckLevel::Ok);
    assert_eq!(status("id -g"), CheckLevel::Fail);
    assert_eq!(status("clang"), CheckLevel::Ok);
    assert_eq!(status("make"), CheckLevel::Fail);
    assert_eq!(status("perl"), CheckLevel::Fail);
    assert_eq!(status("write src"), CheckLevel::Ok);
    assert_eq!(status("write out"), CheckLevel::Ok);
    assert_eq!(status("network dns"), CheckLevel::Ok);
    assert_eq!(status("network http"), CheckLevel::Fail);
    assert_eq!(status("HOME"), CheckLevel::Ok);
    assert_eq!(status("BUILD_NUMBER"), CheckLevel::Ok);

    let host = evaluate(RunnerKind::Host, &values, &expected);
    let status = |name: &str| host.iter().find(|c| c.name == name).unwrap().status;
    assert_eq!(status("network http"), CheckLevel::Ok);
}

#[test]
fn host_tool_flags_point_at_the_sysroot_and_kernel_build_tools() {
    use lunar_core::build::pipeline::{build_env, host_tool_flags};
    let root = tmp("host-flags");
    let m = mounts(&root);
    fs::create_dir_all(root.join("toolchains/host-sysroot/lib/gcc/x86_64-linux/4.8.3")).unwrap();
    let view = host_view(&m, &root.join("hostbin"));
    let (cflags, ldflags) = host_tool_flags(&view).unwrap();
    let sysroot = root.join("toolchains/host-sysroot");
    assert!(cflags.contains(&format!("--sysroot={}/sysroot", sysroot.display())));
    assert!(cflags.contains(&format!(
        "-I{}/include",
        root.join("toolchains/kernel-build-tools").display()
    )));
    assert!(ldflags.contains("lib/gcc/x86_64-linux/4.8.3"));
    assert!(ldflags.contains("-fuse-ld=lld"));
    let env: std::collections::BTreeMap<String, String> =
        build_env(&view, "lunar", 1, "t", None, true)
            .into_iter()
            .collect();
    assert_eq!(env["HOSTCFLAGS"], cflags);
    assert_eq!(env["CCACHE_IGNOREOPTIONS"], "-ffile-prefix-map=*");
    assert_eq!(env["CCACHE_NAMESPACE"], "host-prefix-map-2");
    let container: std::collections::BTreeMap<String, String> =
        build_env(&container_view(&m), "lunar", 1, "t", None, false)
            .into_iter()
            .collect();
    assert!(!container.contains_key("HOSTCFLAGS"));
    assert!(!container.contains_key("CCACHE_NAMESPACE"));

    // musl-only kernel-build-tools (android17-6.18): the host's own libraries.
    let lib64 = root.join("toolchains/kernel-build-tools/lib64");
    fs::create_dir_all(&lib64).unwrap();
    fs::write(lib64.join("libc_musl.so"), "").unwrap();
    assert!(host_tool_flags(&view).is_none());
    let musl: std::collections::BTreeMap<String, String> =
        build_env(&view, "lunar", 1, "t", None, true)
            .into_iter()
            .collect();
    assert!(!musl.contains_key("HOSTCFLAGS"));
    assert!(!musl.contains_key("HOSTLDFLAGS"));
    assert_eq!(musl["CCACHE_NAMESPACE"], "host-prefix-map-2");
}
