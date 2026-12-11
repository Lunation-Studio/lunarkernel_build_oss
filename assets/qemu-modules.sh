meminfo() {
  line="LUNAR-MEM stage=$1"
  while read k v u; do
    case "$k" in MemTotal:|MemFree:) line="$line ${k%:}_kb=$v" ;; esac
  done < /proc/meminfo
  echo "$line"
}
START=1
for arg in $(cat /proc/cmdline); do
  case "$arg" in {{start_parameter}}=*) START=${arg#{{start_parameter}}=} ;; esac
done
meminfo start
if [ -f /{{replay_file}} ]; then
  while read seq part file; do
    timeout -s KILL {{timeout_secs}} insmod "/{{module_dir}}/$part/$file" >/dev/null 2>&1 </dev/null || echo "LUNAR-REPLAY-FAIL seq=$seq"
  done < /{{replay_file}}
  echo "LUNAR-REPLAYED"
fi
while read seq part file; do
  [ "$seq" -lt "$START" ] && continue
  echo "LUNAR-BEGIN seq=$seq part=$part file=$file"
  msg=$(timeout -s KILL {{timeout_secs}} insmod "/{{module_dir}}/$part/$file" 2>&1 </dev/null)
  rc=$?
  [ -n "$msg" ] && echo "LUNAR-INSMOD seq=$seq msg=$(printf '%s' "$msg" | tr '\n' '|')"
  echo "LUNAR-RESULT seq=$seq part=$part file=$file rc=$rc"
done < /{{order_file}}
meminfo end
