// SPDX-License-Identifier: GPL-2.0
/*
 * enable_cdsp_kcfi.c — register the Hexagon CDSP platform device on kernels where the
 * devicetree ships it disabled, so remoteproc binds it and the NPU comes up.
 *
 * The same job as the hand-assembled module beside it (mod.c + mod_meta.S) for the Android
 * 6.6 GKI on the AYN Odin 3, written the ordinary way instead: this one is built with the
 * kernel's own Kbuild against a matching tree, so it gets the section layout, the CFI
 * stubs, the modversions CRCs and __this_module that kernel's loader expects. That turned
 * out to be the difference on 5.15 — hand-built images faulted in flush_module_icache.
 *
 * Source: yantalibal-null/Nexagon-sm8750 src/mod.c (GPL-2.0), whose devicetree-side logic
 * this reproduces: find the disabled node, rewrite `status` through its writable property
 * value, then let of_platform_device_create() register it.
 */
#include <linux/kernel.h>
#include <linux/module.h>
#include <linux/of.h>
#include <linux/of_platform.h>
#include <linux/platform_device.h>

#define CDSP_NODE "/soc/remoteproc-cdsp@32300000"

static char cdsp_okay[] = "okay";

static int __init enable_cdsp_init(void)
{
	struct device_node *np;
	struct property *prop;
	struct platform_device *pdev;

	np = of_find_node_opts_by_path(CDSP_NODE, NULL);
	if (!np) {
		pr_err("enable_cdsp: %s not found\n", CDSP_NODE);
		return -ENODEV;
	}

	prop = of_find_property(np, "status", NULL);
	if (prop) {
		prop->value = cdsp_okay;
		prop->length = sizeof(cdsp_okay);
	}

	pdev = of_platform_device_create(np, NULL, NULL);
	if (!pdev) {
		pr_err("enable_cdsp: of_platform_device_create failed\n");
		return -ENODEV;
	}

	pr_info("enable_cdsp: cdsp platform device registered\n");
	return 0;
}

static void __exit enable_cdsp_exit(void)
{
	pr_info("enable_cdsp: unloaded\n");
}

module_init(enable_cdsp_init);
module_exit(enable_cdsp_exit);
MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("Register the 32300000.remoteproc-cdsp platform device");
