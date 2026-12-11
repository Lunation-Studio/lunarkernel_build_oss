# Kernel-side module blocklist

Let load_module() skip the modules named in
CONFIG_LUNAR_CORE_BLOCKLIST_NAMES. A blocked module is not an
error: the load call returns 0 and nothing is loaded, so user
space that loads every vendor module keeps working. The
module_blacklist= boot parameter is not affected.
