/* SPDX-License-Identifier: Apache-2.0
 *
 * Type-check shim for ci/cross-check.sh (macOS section); not the C library's header. Declares
 * only the functions ring's C code calls. stddef.h is the compiler's own (freestanding) header.
 */
#ifndef REINS_MACOS_CHECK_STRING_H
#define REINS_MACOS_CHECK_STRING_H
#include <stddef.h>
void *memcpy(void *, const void *, size_t);
void *memmove(void *, const void *, size_t);
void *memset(void *, int, size_t);
int memcmp(const void *, const void *, size_t);
size_t strlen(const char *);
#endif
