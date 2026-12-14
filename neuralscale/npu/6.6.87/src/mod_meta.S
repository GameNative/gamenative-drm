.section .init.text, "ax", @progbits
.align 2
.word 0x36b1c5a6
.global init_module
.type init_module, %function
init_module:
    b real_init

.section .exit.text, "ax", @progbits
.align 2
.word 0xa540670c
.global cleanup_module
.type cleanup_module, %function
cleanup_module:
    b real_exit

.section .modinfo, "a", @progbits
.asciz "name=enable_cdsp_kcfi"
.asciz "vermagic=6.6.87-android15-8-maybe-dirty-4k SMP preempt mod_unload modversions aarch64"
.asciz "license=GPL"

.section __versions, "a", @progbits
.align 3
.quad 0x4e276f37
.asciz "module_layout"
.balign 64, 0

.quad 0x92997ed8
.asciz "_printk"
.balign 64, 0

.quad 0x7c497915
.asciz "of_find_node_opts_by_path"
.balign 64, 0

.quad 0x8a964733
.asciz "of_find_property"
.balign 64, 0

.quad 0x1cbd13c2
.asciz "of_platform_device_create"
.balign 64, 0

.section .gnu.linkonce.this_module, "aw", @progbits
.align 6
.global __this_module
.type __this_module, %object
__this_module:
    .space 0x18
    .asciz "enable_cdsp_kcfi"
    .org __this_module + 0x188
    .quad init_module
    .org __this_module + 0x5B8
    .quad cleanup_module
    .org __this_module + 0x600
.size __this_module, 0x600

.section .plt, "ax", @progbits
.space 1024

.section .init.plt, "ax", @progbits
.space 1024

.section .text.ftrace_trampoline, "ax", @progbits
.space 1024
