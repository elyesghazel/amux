/** Pairing codes are eight characters of this alphabet (`src/auth`): no 0, O,
 * 1 or I. Anything else typed or pasted is dropped; a pasted pairing link
 * gives its code. */
export const CODE_LENGTH = 8;
export function cleanCode(raw: string): string {
  const linked = /#pair=([A-Za-z0-9-]+)/.exec(raw);
  return (linked ? linked[1] : raw)
    .toUpperCase()
    .replace(/[^A-HJ-NP-Z2-9]/g, "")
    .slice(0, CODE_LENGTH);
}

/** Only a complete, well-formed startup code may be submitted without user input. */
export function shouldSubmitPairLink(code: string, pairOnLaunch: boolean): boolean {
  return pairOnLaunch && /^[A-HJ-NP-Z2-9]{4}-?[A-HJ-NP-Z2-9]{4}$/i.test(code);
}
