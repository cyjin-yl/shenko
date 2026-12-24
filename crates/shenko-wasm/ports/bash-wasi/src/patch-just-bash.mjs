// Changes the pinned just-bash bundle in ten places. Each text must occur
// exactly once, so a version change fails the build instead of losing a fix.
import { readFileSync, writeFileSync } from "node:fs";

const file = process.argv[2];
const fixes = [
  // `read` and `mapfile` stored UTF-8 input as one character per byte.
  ["let I=M=>s?M:M.replace(", "E=WD(E);let I=M=>s?M:M.replace("],
  ["Re(t,l,i+g,f[g]);return", "Re(t,l,i+g,WD(f[g]));return"],
  // xargs refused an option value joined to its letter, as in `-I{}`.
  ['let P=t[I];if(P==="-I"&&', 'let P=t[I],A=/^-([IdnP])(.+)$/.exec(P);' +
    'if(A){P="-"+A[1];t=[...t.slice(0,I),P,A[2],...t.slice(I+1)]}if(P==="-I"&&'],
  // gzip used Node's Buffer.
  ['function Dc(t){return Buffer.from(t).toString("latin1")}', "function Dc(t){return tB(t)}"],
  [": command not available in browser environments. Exclude '${e}' from your commands or use the Node.js bundle.",
    ": command not found"],
  // A script stopped by its time limit returned nothing. As a limit error it
  // returns what it had printed.
  ['new _e("",`bash: ${e} exceeded execution deadline (${this.limits.maxExecutionTimeMs}ms)\n`)',
    'new x(`${e} ran out of time`,"time")'],
  ['new _e("",`bash: ${r} exceeded its execution deadline\n`)',
    'new x(`${r} ran out of time`,"time")'],
  // Error texts named no file: every path became "<path>". The paths here are
  // the sandbox's own, and the caller has to know which file was meant.
  ["function uI(t,e,n){if(!t)return t;", "function uI(t,e,n){return t;"],
  ["function al(t,e){if(!t)return t;", "function al(t,e){return t;"],
  // A stream that became shorter after it was counted ended the script.
  ["(!Number.isSafeInteger(s)||s<0||s>o)&&", "s=Math.min(s,o),(!Number.isSafeInteger(s)||s<0)&&"],
];
let text = readFileSync(file, "utf8");
for (const [from, to] of fixes) {
  if (text.split(from).length !== 2) throw new Error(`just-bash changed: ${from}`);
  text = text.replace(from, () => to);
}
writeFileSync(file, text);
