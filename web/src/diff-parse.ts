// Parsing of the `workspace_diff` answer (#41).

/** One side of a file in `workspace_diff` (#41). */
export interface DiffHunks {
  hunks?: string[];
  binary?: boolean;
  too_large?: boolean;
}

export interface DiffFile {
  path: string;
  status: "modified" | "added" | "deleted" | "untracked" | "conflict";
  staged?: DiffHunks | null;
  unstaged?: DiffHunks | null;
  untracked?: DiffHunks | null;
  unreadable_name?: boolean;
}

export interface WorkspaceDiff {
  ok: boolean;
  error?: string;
  dir?: string;
  trusted?: boolean;
  files?: DiffFile[];
  more_files?: number;
}

export interface Line {
  kind: "ad" | "dl" | "cx" | "nl";
  text: string;
  /** The line number in the new file, else the old one. */
  n: number | null;
}

/** The `@@` line and numbered lines of a hunk. */
export function parseHunk(hunk: string): { header: string; lines: Line[] } {
  const rows = hunk.endsWith("\n") ? hunk.slice(0, -1).split("\n") : hunk.split("\n");
  const header = rows.shift() ?? "";
  const m = /^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/.exec(header);
  let old = m ? Number(m[1]) : 0;
  let now = m ? Number(m[2]) : 0;
  const lines = rows.map((row): Line => {
    const text = row.slice(1);
    switch (row[0]) {
      case "+":
        return { kind: "ad", text, n: now++ };
      case "-":
        return { kind: "dl", text, n: old++ };
      case "\\":
        return { kind: "nl", text: row, n: null };
      default:
        old++;
        return { kind: "cx", text, n: now++ };
    }
  });
  return { header, lines };
}

/** Lines added and removed over every hunk. */
export function tally(files: DiffFile[]): { add: number; del: number } {
  let add = 0;
  let del = 0;
  for (const f of files) {
    for (const side of [f.staged, f.unstaged, f.untracked]) {
      for (const h of side?.hunks ?? []) {
        for (const l of parseHunk(h).lines) {
          if (l.kind === "ad") add++;
          if (l.kind === "dl") del++;
        }
      }
    }
  }
  return { add, del };
}

