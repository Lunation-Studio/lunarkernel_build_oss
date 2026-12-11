# Kernel-side module swap

Let load_module() replace the image of a stock module with a
module image built into the kernel. Replacements come in groups
that are swapped all or nothing: the first member of a group that
loads decides it. If its sha256 (without the module signature) is
on the allowlist, the group is replaced and every later member
must be an allowlisted stock image too, or its load is refused;
otherwise the group stays stock and every member loads unchanged.
A replacement goes through the signature, ELF and modinfo checks
again and must carry the name of the module it replaces.
