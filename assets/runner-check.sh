SRC=$1
OUT=$2
k() { printf 'K\t%s\t%s\t%s\n' "$1" "$2" "$3"; }
ver() {
  name=$1; line=$2; shift 2
  if p=$(command -v "$1"); then
    out=$("$@" 2>&1 | sed -n "${line}p")
    k "$name" ok "$p: $out"
  else
    k "$name" fail "not found in PATH"
  fi
}
k uid ok "$(id -u)"
k gid ok "$(id -g)"
ver clang 1 clang --version
ver ld.lld 1 ld.lld --version
ver make 1 make --version
ver perl 2 perl -v
ver python3 1 python3 --version
ver bc 1 bc --version
ver bison 1 bison --version
ver flex 1 flex --version
ver m4 1 m4 --version
ver pahole 1 pahole --version
ver ccache 1 ccache --version
ver openssl 1 openssl version
ver git 1 git --version
if ( : > "$OUT/.lunar-write-test" ) 2>/dev/null; then
  rm -f "$OUT/.lunar-write-test"; k out_write ok writable
else
  k out_write fail "not writable"
fi
if ( : > "$SRC/.lunar-write-test" ) 2>/dev/null; then
  rm -f "$SRC/.lunar-write-test"; k src_write writable ""
else
  k src_write readonly ""
fi
cat > "$OUT/hello.c" <<'EOT'
#include <stdio.h>
#include <libelf.h>
#include <openssl/evp.h>
int main(void)
{
	printf("libelf %s, %s\n", elf_version(EV_CURRENT) == EV_NONE ? "failed" : "ok", OpenSSL_version(0));
	return 0;
}
EOT
if clang -fuse-ld=lld -o "$OUT/hello" "$OUT/hello.c" -lelf -lcrypto > "$OUT/hello.log" 2>&1; then
  k compile ok "$("$OUT/hello" 2>&1 | head -n 1)"
else
  k compile fail "$(head -n 1 "$OUT/hello.log")"
fi
rm -f "$OUT/hello" "$OUT/hello.c" "$OUT/hello.log"
if python3 -c 'import socket; socket.gethostbyname("example.com")' 2>/dev/null; then
  k net_dns reachable ""
else
  k net_dns blocked ""
fi
if python3 -c 'import urllib.request; urllib.request.urlopen("http://example.com", timeout=5)' 2>/dev/null; then
  k net_http reachable ""
else
  k net_http blocked ""
fi
k arch ok "$(uname -m)"
if [ -r /proc/self/status ] && [ -d /proc/self/fd ]; then
  k proc ok mounted
else
  k proc fail "not mounted"
fi
missing=
for d in null zero urandom; do
  [ -c "/dev/$d" ] || missing="$missing /dev/$d"
done
[ -d /dev/fd/ ] || missing="$missing /dev/fd"
if [ -z "$missing" ]; then k dev ok "/dev/null /dev/zero /dev/urandom /dev/fd"; else k dev fail "missing:$missing"; fi
k nofile ok "$(ulimit -n) $(ulimit -Hn)"
# mkdir creates the probe exclusively: it never follows or truncates a file
# that someone else put at that path.
if mkdir "/tmp/.lunar-write-test.$$" 2>/dev/null; then
  rmdir "/tmp/.lunar-write-test.$$"; k tmp_root writable ""
else
  k tmp_root readonly ""
fi
if [ -r /sys/fs/cgroup/memory.peak ]; then k cgroup_peak available ""; else k cgroup_peak missing ""; fi
k home ok "$HOME"
k tmpdir ok "$TMPDIR"
k cwd ok "$(pwd)"
k locale ok "TZ=$TZ LANG=$LANG LC_ALL=$LC_ALL"
k path ok "$PATH"
k env ok "$(env | cut -d= -f1 | sort | tr '\n' ' ')"
if [ -n "${BUILD_NUMBER+x}" ]; then k build_number fail "set"; else k build_number ok "unset"; fi
