# AnyKernel3 packaging

Chinese copy: [packaging.md](../../zh-CN/reference/packaging.md).

How `lunar` packages a build as an AnyKernel3 (AK3) zip.

## Upstream and revision pinning

- The project uses the official osm0sis upstream without a fork. In `[ak3]` in `lunar.toml`, set `repo = "https://github.com/osm0sis/AnyKernel3"` and `ref = "master"` (a branch name, tag, or 40-character commit hash).
- `lunar ak3 fetch [--update]` works as follows.
  - If `--update` is absent and `[ak3]` in `lunar.lock` (`repo`, `ref`, `commit`, `content_sha256`) matches `lunar.toml`, use the locked commit without resolving it over the network. Otherwise, resolve `ref` with `git ls-remote` (use `refs/heads/<ref>` for branches).
  - If the target `cache/ak3/<first 12 characters of commit>/` does not exist, run `git init` + `git fetch --depth=1 <repo> <commit>` + `checkout`. Verify that HEAD matches the commit, remove `.git`, calculate the content hash (the same `tree_hash` as `lunar toolchain fetch`, covering paths, executable bits, and file hashes), rename the directory, and make it read-only.
  - If the directory already exists, recalculate the content hash. If the commit matches the lock but the hash differs, report an error and tell the user to delete the directory and fetch again.
  - Write `[ak3] repo / ref / commit / content_sha256` to `lunar.lock`.
- Before packaging (at the start of `lunar package` and `lunar build`), run `ensure` to "reuse the locked revision if present, or fetch it if missing" and verify the content hash again. `lunar build` fetches AK3 and checks `image` before compiling so it can detect missing inputs early.

## License and attribution

- The AK3 scripts (`anykernel.sh`, `tools/ak3-core.sh`, `META-INF/.../update-binary`, and others) are copyright Chris Renshaw (osm0sis) and contributors under a **BSD-style license ("permitted (subject to the limitations in the disclaimer below)", with three clauses and a patent disclaimer)**.
  - Binary redistribution requires reproducing the copyright notice, list of conditions, and disclaimer in the accompanying materials, so each package includes the upstream `LICENSE`. The upstream README also explicitly states "The LICENSE file must remain in the final zip to comply with licenses for binary redistribution and the license of the AK3 scripts".
  - The names of the copyright holders or contributors may not be used to endorse derived products. The license grants no patent rights.
  - Our generated `anykernel.sh` is derived from the upstream template. It retains the upstream header comment ("AnyKernel3 Ramdisk Mod Script / osm0sis @ xda-developers") and is subject to the same license. `update-binary` prints "AnyKernel3 by osm0sis @ xda-developers" during installation. Keep that output as is.
- `LICENSE` also lists the individual licenses for the bundled binaries.
  - `magiskboot` and `magiskpolicy` (Magisk) use GPLv3+. The notice under section 6(d) describes them as "unmodified official build artifacts". The source is at https://github.com/topjohnwu/Magisk.
  - `busybox` uses GPLv2. It is a modified, self-built version. The notice under section 3(b) gives source locations (git.busybox.net, osm0sis/android-busybox-ndk), **but states "pre-patched source tree used to build available upon request"**. The pre-patched source is private and must be requested from upstream. The public release notes need to explain this and give the AK3 commit.
  - `lptools_static`, `fec`, and `snapshotupdater_static` use Apache 2.0. `httools_static` uses MIT.
- The kernel itself uses GPLv2. Distributing the kernel and these tools together in the zip is mere aggregation. Neither is derived from the other.
- Our packages **retain `LICENSE`** and **exclude `README.md`** (upstream's own packaging command also excludes it, and attribution and licensing do not depend on it), `.git*`, and `.github/`.

## Generated anykernel.sh

Follow the upstream `anykernel.sh` template. Keep the header comment, the `properties() { '...'; }` block, the variable block with `BLOCK` and other variables, and `. tools/ak3-core.sh;` (marked DO NOT REMOVE upstream). GKI devices replace only the kernel in boot, so use the "OG AK" method from the upstream README. `split_boot` splits the image without unpacking the ramdisk, and `flash_boot` repacks it without changing the ramdisk. The upstream example for vendor_kernel_boot uses the same approach. Use only upstream AK3 functions.

- Set the properties `kernel.string=<[package.ak3] kernel_string> <version>`, `do.devicecheck=0`, `do.modules=0`, `do.systemless=0`, `do.cleanup=1`, and `do.cleanuponabort=0`. Leave `device.name1..5` and `supported.*` empty.
- Set the variables `BLOCK=boot`, `IS_SLOT_DEVICE=auto`, `RAMDISK_COMPRESSION=auto`, and `PATCH_VBMETA_FLAG=auto`.
- Print the following installation output with `ui_print` after `. tools/ak3-core.sh;`, which provides `ui_print`. The upstream `update-binary` prints `kernel.string` and its own attribution first.
  1. For ogki packages, print `[release.ogki] install_warning` first (folded into one line), followed by a blank line.
  2. Print `<kernel_string> <GKI|OGKI> <version>`, `Source: <source-id>`, and `Kernel release: <uname -r>`.
  3. For each unsafe key of the build, in the order of the key names, print a blank line and `WARNING: unsafe option <key> is enabled.`, then the banner lines that the key's plugin registers (at most 3 lines of at most 60 printable ASCII characters, [Unsafe keys](plugins.md#unsafe-keys)). For `force_module_load`, these are `Modversions and vermagic checks are disabled.` and `Use this build only on devices that need it.` lunar checks the banner against these limits when it records the build and again when it packages, and it refuses a `build.json` written by an older lunar.
- Escape strings using shell single quotes (escape `'` as `'\''`). Restrict `kernel_string` to printable ASCII without single quotes because the `properties` block is itself a single-quoted string.
- There is no brand check.

## Package contents

- Include upstream files except `.git*`, `.github/`, `README.md`, any file named `placeholder` (upstream `setup_ak` also deletes these), the root `anykernel.sh` (replaced with ours), and sample kernel files in the root (`Image*`, `zImage*`, none currently upstream). Keep everything else as is, including `META-INF/`, `tools/`, and `LICENSE`.
- Put our `anykernel.sh` and the built `Image` in the root directory. Before packaging, verify that the Image sha256 matches the value recorded in `build.json`. Currently, only `image = "Image"` is supported. `Image.gz` and `Image.lz4` cause a configuration error ("not supported yet", exit code 4).
- Name the file `<[release.<line>] package_prefix>-<version>-<source-id>[-<suffix>...].zip` (take the line from the source flavor; each unsafe key of the build adds its `-<suffix>` in the order of the key names, `-forceload` for `force_module_load`) and put it in `dist/<id>/`. See [Filenames and tags](versions.md#filenames-and-tags) for the rules.

## Reproducibility

The same inputs produce a byte-for-byte identical zip.
- Sort entries by path in byte order and include only files (omit directory entries).
- Take the timestamp from `source_date_epoch` in `build.json` (the source commit time, also used as `SOURCE_DATE_EPOCH`) and convert it to UTC DOS time (2-second precision, with dates before 1980 treated as 1980-01-01).
- Use fixed permissions. Set upstream files with executable bits (binaries and scripts in `tools/*`, and `update-binary`) and our `anykernel.sh` to 0755, and everything else to 0644. Omit extra fields such as uid/gid and extended timestamps (the zip Unix attributes contain only permissions).
- Use deflate at a fixed compression level of 9 with `zip` 9.9.0. Enable only `deflate-flate2-zlib-rs`, a pure Rust implementation. `zip` 9.9 requires Rust 1.89. Pin `=9.9.0` so that an update is a deliberate change (versions before 9.0.5 have known advisories).
- Build the zip comment solely from information already recorded in `build.json` (including the lunar commit at build time instead of the current commit), so repackaging later (`lunar package <build-id>`) produces the same file.
- When repackaging the same `build-id`, leave the file alone if the contents match. Require `--force` if they differ.

The zip comment is ASCII only and can be viewed with `unzip -z`. It contains one item per line, in this order: `<kernel_string> <GKI|OGKI> <version>`, `line`, `version`, `source`, `profile`, `tag (<full commit>)`, `kernel release`, `features` (with modes), `unsafe`, `toolchain: clang <version>`, `vendor` (lunar's locked commit, or `dirty (working tree on <HEAD>)` when a repository with features came from a working tree, with `of <id>` for another repository than lunar's: `dirty (working tree of <id> on <HEAD>)`), `ak3` (commit), and `lunar` (the first 8 characters of the commit, with `-dirty` appended if the work tree has changes).

## Commands and logs

- `lunar package <build-id> [--force]` packages `dist/<id>/`. Before it reads the Image, it checks the scan record of `build.json` the way `lunar verify` does ([The scan stage](plugins.md#the-scan-stage)): a build from a vendor without it, or with one that does not add up, leaves the runtime provider out or disagrees with the vendor record, a build without a vendor that planned features, selected a Rust runtime provider or has a record, and a build whose vendor record is neither locked nor a working tree, are not packaged. The same goes for the inspect record under `plugins.<plugin>.inspect` ([The inspect stage](plugins.md#the-inspect-stage)): a build whose scan record has units but no inspect record, or whose record does not add up or, for a locked build, disagrees with the plugin's gates and the contributors at the locked commit, is not packaged. The package of a working-tree build says that the vendor was dirty. `lunar build` packages automatically after the KMI check passes if the profile has `[package.ak3]`. If the KMI check fails, it skips packaging and records this in `warnings`.
- The `package` object in `build.json` contains `name`, `path`, `sha256`, `size`, `ak3_commit`, and `unchanged`. `lunar build` prints these at the end.
- For module mode later, provide a separate flashable module zip (Magisk module format) containing `.ko` files and a script to load them at boot. For now, reserve a place in the feature's `modes`.
