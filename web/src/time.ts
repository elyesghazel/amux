// Times typed into the schedule form: "9:30", "0930", "9.30", "9" and
// "21h05" all mean a 24-hour HH:MM. Anything else is refused.

/** The time as HH:MM, or null when `raw` is not a time of day. */
export function parseTime(raw: string): string | null {
  const s = raw.trim().toLowerCase();
  let m = /^(\d{1,2})(?:\s*[:.h]\s*(\d{2}))?$/.exec(s);
  if (!m) {
    const packed = /^(\d{1,2})(\d{2})$/.exec(s);
    if (!packed) return null;
    m = packed;
  }
  const h = Number(m[1]);
  const min = m[2] === undefined ? 0 : Number(m[2]);
  if (h > 23 || min > 59) return null;
  return `${String(h).padStart(2, "0")}:${String(min).padStart(2, "0")}`;
}

export const TIME_ERROR = "Enter a time from 00:00 to 23:59, e.g. 09:30";
