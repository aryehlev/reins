// Paths of the repository this package lives in, for the tests.
import { existsSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

/** bindings/typescript. */
export const packageDir = resolve(dirname(fileURLToPath(import.meta.url)), "..");

/** The root of the repository. */
export const repoRoot = resolve(packageDir, "..", "..");

/** The protocol directory, when the package is inside the repository. */
export const protocolDir = join(repoRoot, "protocol");

/** Whether the protocol directory is next to the package. */
export const haveProtocol = existsSync(join(protocolDir, "fixtures", "MANIFEST.json"));
