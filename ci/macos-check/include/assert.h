/* SPDX-License-Identifier: Apache-2.0
 *
 * Type-check shim for ci/cross-check.sh (macOS section); not the C library's header. The check
 * compiles with -nostdlibinc, so the host's headers are never mixed in; assertions compile to
 * nothing in objects that are never linked or run.
 */
#ifndef REINS_MACOS_CHECK_ASSERT_H
#define REINS_MACOS_CHECK_ASSERT_H
#define assert(x) ((void)0)
#endif
