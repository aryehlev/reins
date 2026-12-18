/* SPDX-License-Identifier: Apache-2.0
 *
 * Type-check shim for ci/cross-check.sh (macOS section); not Apple's header. There is no macOS
 * SDK on the machine that runs the check, and ring's build includes this header to learn the
 * target. Only the macros ring reads are defined. The objects compiled with it are never linked.
 */
#ifndef REINS_MACOS_CHECK_TARGET_CONDITIONALS_H
#define REINS_MACOS_CHECK_TARGET_CONDITIONALS_H
#define TARGET_OS_MAC 1
#define TARGET_OS_OSX 1
#define TARGET_OS_IPHONE 0
#define TARGET_OS_IOS 0
#define TARGET_OS_MACCATALYST 0
#define TARGET_OS_SIMULATOR 0
#define TARGET_OS_TV 0
#define TARGET_OS_WATCH 0
#define TARGET_OS_VISION 0
#define TARGET_OS_EMBEDDED 0
#endif
