// SPDX-License-Identifier: Apache-2.0
use super::*;
use lunar_plugin_api::facts::{ParamFile, ParamType, RustParam};

/// The rows the scan finds in the files `files` (path, text), sorted and deduplicated.
fn rows(files: &[(&str, &str)]) -> Vec<String> {
    rows_with(files, &RustParams::default())
}

/// [`rows`] with the parameter facts `params` of the Rust files.
fn rows_with(files: &[(&str, &str)], params: &RustParams) -> Vec<String> {
    let paths: Vec<String> = files.iter().map(|(p, _)| p.to_string()).collect();
    let read = |path: &str| {
        files
            .iter()
            .find(|(p, _)| *p == path)
            .map(|(_, t)| t.to_string())
    };
    let abi = AbiFacts::default();
    let crates = RustCrates::default();
    let nodes: BTreeSet<Node> = scan(&paths, None, &abi, params, &crates, read)
        .into_iter()
        .map(|site| site.node)
        .collect();
    nodes.iter().map(Node::row).collect()
}

#[test]
fn c_parents_resolve_through_one_literal_assignment_in_the_function() {
    let c = r#"
static struct proc_dir_entry *root, *sub, *twice;
static struct dentry *dbg;
static int init(void)
{
	root = proc_mkdir("top", NULL);
	sub = proc_mkdir_mode("sub", 0555, root);
	proc_create_data("leaf", 0644, sub, &ops, NULL);
	proc_create("loose", 0600, unknown, &ops);
	twice = proc_mkdir("a", NULL);
	twice = proc_mkdir("b", NULL);
	proc_create_single("x", 0444, twice, show);
	proc_symlink("link", root, "target");
	proc_create(NAME_MACRO, 0444, NULL, &ops);
	dbg = debugfs_create_dir("d", NULL);
	debugfs_create_u32("count", 0444, dbg, &count);
	debugfs_create_symlink("alias", NULL, "../d");
	kobj = kobject_create_and_add("k", mm_kobj);
	child = kobject_create_and_add("c", kobj);
	other = kobject_create_and_add(name, power_kobj);
	device_create(cls, NULL, devt, NULL, "fixed");
	device_create(cls, NULL, devt, NULL, "fmt%d", i);
	/* proc_create("commented", 0644, NULL, &ops); */
	return 0;
}
"#;
    assert_eq!(
        rows(&[("a.c", c)]),
        [
            "debugfs\talias\t-",
            "debugfs\td/\t-",
            "debugfs\td/count\t0444",
            "dev\tfixed\t-",
            "proc\t?/loose\t0600",
            "proc\t?/x\t0444",
            "proc\ta/\t-",
            "proc\tb/\t-",
            "proc\ttop/\t-",
            "proc\ttop/link\t-",
            "proc\ttop/sub/\t0555",
            "proc\ttop/sub/leaf\t0644",
            "sysfs\tkernel/mm/k/\t-",
            "sysfs\tkernel/mm/k/c/\t-",
        ]
    );
}

#[test]
fn c_tables_attributes_and_ioctls() {
    let header = r#"
#define MAGIC 0x5C
#define BIG_MAGIC 'B'
struct req { __u32 a; __u64 b[2]; };
_Static_assert(sizeof(struct req) == 24, "abi");
#define REQ_SET _IOW(MAGIC, 1, struct req)
#define REQ_GET \
	_IOWR(MAGIC, 0x02, struct req)
#define REQ_NOP _IO('x', 3)
#define REQ_INT _IOR(BIG_MAGIC, 4, int)
#define REQ_PTR _IOW(MAGIC, 5, void *)
#define REQ_UNKNOWN _IOR(MAGIC, 6, struct unknown)
#define NOT_IOCTL (1 << 3)
"#;
    let c = r#"
static struct ctl_table table[] = {
	{ .procname = "one", .mode = 0644, },
	{ .procname = "two", .mode = S_IRUGO, },
};
static struct ctl_table elsewhere_used[] = { { .procname = "unused" } };
#define ATTR_RW(_name) static struct kobj_attribute _name##_attr = __ATTR_RW(_name)
#define ATTR_MODE(n, m) static DEVICE_ATTR(n, m, n##_show, NULL)
ATTR_RW(wrapped);
ATTR_MODE(moded, 0400);
static DEVICE_ATTR(plain, 0644, plain_show, plain_store);
static DEVICE_ATTR_RO(ro_attr);
static DEVICE_ATTR_ADMIN_RO(admin_ro_attr);
static DEVICE_ATTR_ADMIN_RW(admin_rw_attr);
static struct kobj_attribute k_attr = __ATTR_WO(wo_attr);
static void f(void)
{
	register_sysctl("lunar/x", table);
	register_sysctl("lunar/y", other_file_table);
	lunar_stats_dir_get("core", "x");
	lunar_stats_file_add(dir, &stats);
}
"#;
    assert_eq!(
        rows(&[("a.c", c), ("uapi.h", header)]),
        [
            "ioctl\tREQ_GET\t0xc0185c02",
            "ioctl\tREQ_INT\t0x80044204",
            "ioctl\tREQ_NOP\t0x7803",
            "ioctl\tREQ_PTR\t0x40085c05",
            "ioctl\tREQ_SET\t0x40185c01",
            "ioctl\tREQ_UNKNOWN\t?",
            "sysctl\tlunar/x/one\t0644",
            "sysctl\tlunar/x/two\t-",
            "sysctl\tlunar/y/\t-",
            "sysfs\t?/admin_ro_attr\tadmin-ro",
            "sysfs\t?/admin_rw_attr\tadmin-rw",
            "sysfs\t?/moded\t0400",
            "sysfs\t?/plain\t0644",
            "sysfs\t?/ro_attr\tro",
            "sysfs\t?/wo_attr\two",
            "sysfs\t?/wrapped\trw",
            "sysfs\tkernel/lunar/core/x/stats\t-",
        ]
    );
}

#[test]
fn c_parents_resolve_only_within_the_function_of_the_call() {
    // C: the same variable in two functions; a parameter of the same name elsewhere.
    let c = r#"
static struct proc_dir_entry *d;
static void one(void)
{
	d = proc_mkdir("one", NULL);
	proc_create("x", 0444, d, &ops);
}
static void two(void)
{
	d = proc_mkdir("two", NULL);
	proc_create("y", 0444, d, &ops);
}
static void three(struct proc_dir_entry *p)
{
	proc_create("z", 0444, p, &ops);
}
static struct proc_dir_entry *p_dir;
static void four(void)
{
	p_dir = proc_mkdir("four", NULL);
}
static void five(void)
{
	proc_create("w", 0444, p_dir, &ops);
}
"#;
    assert_eq!(
        rows(&[("a.c", c)]),
        [
            "proc\t?/w\t0444",
            "proc\t?/z\t0444",
            "proc\tfour/\t-",
            "proc\tone/\t-",
            "proc\tone/x\t0444",
            "proc\ttwo/\t-",
            "proc\ttwo/y\t0444",
        ]
    );
}

#[test]
fn numbers_in_quoted_text_are_not_literals() {
    let text = "pr_info(\"retry after 30 seconds, see 0x10\");\nlet c = '7';\nint a = 31;\n";
    assert_eq!(int_literals(text), [31].into_iter().collect());
    assert_eq!(hex_literals(text), BTreeSet::new());
    assert!(string_literals(text).contains("retry after 30 seconds, see 0x10"));
}

#[test]
fn module_parameters_come_from_the_parameter_scan() {
    let c = "module_param(level, int, 0644);\nmodule_param_cb(run, &ops, NULL, S_IRUGO);\n";
    let rust = "lunar::params! { LIMIT: i32 { prefix: sched_walt, perm: root_read }, FLAG: bool { perm: group_rw }, }";
    let param = |name: &str, kind, perm, written: &str| RustParam {
        name: name.into(),
        kind: Some(kind),
        perm: Some(perm),
        perm_unread: None,
        default: None,
        descriptions: Vec::new(),
        written: written.into(),
        line: 1,
        prefix: None,
        symbol: None,
        conditional: false,
        array: false,
    };
    let params = RustParams {
        files: vec![ParamFile {
            path: "main.rs".into(),
            blocks: vec![1],
            nul_descriptions: Vec::new(),
            declared: vec![
                RustParam {
                    prefix: Some("sched_walt".into()),
                    ..param("limit", ParamType::Int, 0o400, "i32")
                },
                param("flag", ParamType::Bool, 0o660, "bool"),
            ],
        }],
    };
    assert_eq!(
        rows_with(
            &[
                ("a.c", c),
                ("main.rs", rust),
                (
                    "patches/0001-x.patch",
                    "+proc_create(\"p\", 0, NULL, &o);\n"
                )
            ],
            &params
        ),
        [
            "param\tflag\t0660",
            "param\tlevel\t0644",
            "param\tlimit\t0400",
            "param\trun\t-"
        ]
    );
}

#[test]
fn the_golden_round_trips_and_its_layout_is_checked() {
    let nodes: BTreeSet<Node> = [
        Node::new("sysfs", "?/b", "rw"),
        Node::new("proc", "a/", "-"),
        Node::new("ioctl", "X", "0x1"),
    ]
    .into_iter()
    .collect();
    let text = render(&nodes).unwrap();
    assert_eq!(
        text,
        format!("# {MARKER}\nioctl\tX\t0x1\nproc\ta/\t-\nsysfs\t?/b\trw\n")
    );
    let (lines, errors) = parse(&text);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(
        lines.into_iter().map(|l| l.node).collect::<BTreeSet<_>>(),
        nodes
    );
    assert_eq!(render(&BTreeSet::new()), None);
    let numbers = |text: &str| -> Vec<usize> { parse(text).1.iter().map(|(n, _)| *n).collect() };
    let header = format!("# {MARKER}\n");
    assert_eq!(numbers("proc\ta/\t-\n"), [1]);
    assert_eq!(
        numbers(&format!("{header}sysfs\t?/b\trw\nproc\ta/\t-\n")),
        [3]
    );
    assert_eq!(numbers(&format!("{header}proc\ta/\t-\nproc\ta/\t-\n")), [3]);
    assert_eq!(
        numbers(&format!("{header}\nproc a/ -\nweird\tx\t-\n")),
        [2, 3, 4]
    );
}

#[test]
fn hand_entries_are_checked_by_their_leaf() {
    assert_eq!(
        hand_leaf("sysfs", "/sys/class/x/dev (0444, major:1)").as_deref(),
        Some("dev")
    );
    assert_eq!(
        hand_leaf("proc", "/proc/sla/config (0644): enable, ports").as_deref(),
        Some("config")
    );
    assert_eq!(
        hand_leaf("debugfs", "/sys/kernel/debug/u -> ../../class/u").as_deref(),
        Some("u")
    );
    assert_eq!(
        hand_leaf("cgroup", "memory.reclaim").as_deref(),
        Some("reclaim")
    );
    assert_eq!(
        hand_leaf("netlink", "NETLINK_X (31)").as_deref(),
        Some("NETLINK_X")
    );
    let literals = string_literals("x = \"%s_mmap\"; y = b\"_stats\\0\"; '\"'; \"io/enable\"");
    assert!(leaf_is_written("<iface>_mmap", &literals));
    assert!(leaf_is_written("_stats", &literals));
    assert!(leaf_is_written(
        "policy{cluster}",
        &string_literals("\"policy%d\"")
    ));
    assert!(leaf_is_written("enable", &literals));
    assert!(!leaf_is_written("disable", &literals));
    assert_eq!(
        hex_literals("a 0x4008_7001 b 0XFF c x0x1 0x"),
        [0x40087001, 0xff].into_iter().collect()
    );
}
