import { isAbsolute, relative, resolve, sep } from 'node:path';

/**
 * Returns true only when `candidate` resolves to a strict child of `root`.
 * Uses path.relative so Windows backslashes and POSIX slashes behave the same
 * and sibling directories sharing a prefix (evidence vs evidence-other) are
 * rejected.
 */
export function isPathInside(root: string, candidate: string): boolean {
  const resolvedRoot = resolve(root);
  const resolvedCandidate = resolve(candidate);
  const rel = relative(resolvedRoot, resolvedCandidate);
  if (rel === '' || isAbsolute(rel)) return false;
  return rel !== '..' && !rel.startsWith(`..${sep}`);
}
