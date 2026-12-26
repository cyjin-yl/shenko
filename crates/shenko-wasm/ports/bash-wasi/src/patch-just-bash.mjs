// Changes the pinned just-bash bundle in exact-once places. Each text must
// occur exactly once, so a version change fails the build instead of losing a fix.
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
  // awk: support -f <file>, --version / -V / -W version, joined -v, and `--`.
  [
    'options:["-F FS      use FS as field separator","-v VAR=VAL assign VAL to variable VAR","    --help display this help and exit"]',
    'options:["-F FS      use FS as field separator","-f FILE    read program source from FILE","-v VAR=VAL assign VAL to variable VAR","    --version display version information and exit","    --help display this help and exit"]',
  ],
  [
    'let r=new es(/\\s+/),s=" ",i=Object.create(null),o=0;for(let C=0;C<t.length;C++){let g=t[C];if(g==="-F"&&C+1<t.length)s=sp(t[++C]),r=Ny(s),o=C+1;else if(g.startsWith("-F"))s=sp(g.slice(2)),r=Ny(s),o=C+1;else if(g==="-v"&&C+1<t.length){let w=t[++C],b=w.indexOf("=");if(b>0){let E=w.slice(0,b),y=sp(w.slice(b+1));i[E]=y}o=C+1}else{if(g.startsWith("--"))return ue("awk",g);if(g.startsWith("-")&&g.length>1){let w=g[1];if(w!=="F"&&w!=="v")return ue("awk",`-${w}`);o=C+1}else if(!g.startsWith("-")){o=C;break}}}if(o>=t.length)return{stdout:"",stderr:`awk: missing program\n`,exitCode:1};let a=t[o],l=t.slice(o+1),',
    'let r=new es(/\\s+/),s=" ",i=Object.create(null),o=0,pf=[];for(let C=0;C<t.length;C++){let g=t[C];if(g==="--version"||g==="-V"||g==="-Wversion"||(g==="-W"&&C+1<t.length&&t[C+1]==="version"))return{stdout:"just-bash awk 3.6.5\\n",stderr:"",exitCode:0};if(g==="--"){o=C+1;break}if(g==="-F"&&C+1<t.length)s=sp(t[++C]),r=Ny(s),o=C+1;else if(g.startsWith("-F")&&g.length>2)s=sp(g.slice(2)),r=Ny(s),o=C+1;else if(g==="-f"&&C+1<t.length)pf.push(t[++C]),o=C+1;else if(g.startsWith("-f")&&g.length>2)pf.push(g.slice(2)),o=C+1;else if((g==="-v"&&C+1<t.length)||(g.startsWith("-v")&&g.length>2)){let w=g==="-v"?t[++C]:g.slice(2),b=w.indexOf("=");if(b>0){let E=w.slice(0,b),y=sp(w.slice(b+1));i[E]=y}o=C+1}else{if(g.startsWith("--"))return ue("awk",g);if(g.startsWith("-")&&g.length>1){let w=g[1];if(w!=="F"&&w!=="v"&&w!=="f")return ue("awk",`-${w}`);o=C+1}else if(!g.startsWith("-")){o=C;break}}}let a,l;if(pf.length>0){let ps=[];for(let fp of pf){if(fp==="-")ps.push(be(e.stdin));else{let ap=e.fs.resolvePath(e.cwd,fp);try{ps.push(await n("program file read",()=>e.fs.readFile(ap)))}catch(S){return k(S),{stdout:"",stderr:`awk: ${fp}: No such file or directory\\n`,exitCode:1}}}}a=ps.join("\\n");l=t.slice(o)}else{if(o>=t.length)return{stdout:"",stderr:`awk: missing program\n`,exitCode:1};a=t[o];l=t.slice(o+1)}let ',
  ],
  // awk: add gawk bitwise builtins (and, or, xor, lshift, rshift, compl).
  [
    '["srand",yF],["system",',
    '["srand",yF],["and",async(t,e,n)=>{if(t.length<2)return 0;let u=v=>BigInt.asUintN(53,BigInt(Number.isFinite(v)?Math.trunc(v):0)),r=u(lr(await n.evalExpr(t[0])));for(let s=1;s<t.length;s++)r&=u(lr(await n.evalExpr(t[s])));return Number(r)}],["or",async(t,e,n)=>{if(t.length<2)return 0;let u=v=>BigInt.asUintN(53,BigInt(Number.isFinite(v)?Math.trunc(v):0)),r=u(lr(await n.evalExpr(t[0])));for(let s=1;s<t.length;s++)r|=u(lr(await n.evalExpr(t[s])));return Number(r)}],["xor",async(t,e,n)=>{if(t.length<2)return 0;let u=v=>BigInt.asUintN(53,BigInt(Number.isFinite(v)?Math.trunc(v):0)),r=u(lr(await n.evalExpr(t[0])));for(let s=1;s<t.length;s++)r^=u(lr(await n.evalExpr(t[s])));return Number(r)}],["lshift",async(t,e,n)=>{if(t.length<2)return 0;let v=lr(await n.evalExpr(t[0])),c=lr(await n.evalExpr(t[1])),s=Number.isFinite(c)?Math.trunc(c):-1;if(s<0||s>=53)return 0;let r=BigInt.asUintN(53,BigInt(Number.isFinite(v)?Math.trunc(v):0));return Number(BigInt.asUintN(53,r<<BigInt(s)))}],["rshift",async(t,e,n)=>{if(t.length<2)return 0;let v=lr(await n.evalExpr(t[0])),c=lr(await n.evalExpr(t[1])),s=Number.isFinite(c)?Math.trunc(c):-1;if(s<0||s>=53)return 0;let r=BigInt.asUintN(53,BigInt(Number.isFinite(v)?Math.trunc(v):0));return Number(r>>BigInt(s))}],["compl",async(t,e,n)=>{if(t.length===0)return 0;let v=lr(await n.evalExpr(t[0])),r=BigInt.asUintN(53,BigInt(Number.isFinite(v)?Math.trunc(v):0));return Number(BigInt.asUintN(53,~r))}],["system",',
  ],
  // awk: propagate executionScope into loops so long awk scripts obey
  // maxExecutionTimeMs and preserve partial output on timeout.
  [
    'coverage:e.coverage,requireDefenseContext:e.requireDefenseContext});d.FS=s',
    'coverage:e.coverage,requireDefenseContext:e.requireDefenseContext,executionScope:e.executionScope});d.FS=s',
  ],
  [
    'coverage:c,requireDefenseContext:u}=t;return{FS:" "',
    'coverage:c,requireDefenseContext:u,executionScope:ec}=t;return{FS:" ",executionScope:ec',
  ],
  [
    'if(n++,n>t.maxIterations)throw new x(`awk: while loop exceeded maximum iterations (${t.maxIterations})`,"iterations",t.output);',
    'if(n++,(n&255)===0&&t.executionScope?.throwIfAborted("awk"),n>t.maxIterations)throw new x(`awk: while loop exceeded maximum iterations (${t.maxIterations})`,"iterations",t.output);',
  ],
  [
    'if(n++,n>t.maxIterations)throw new x(`awk: do-while loop exceeded maximum iterations (${t.maxIterations})`,"iterations",t.output);',
    'if(n++,(n&255)===0&&t.executionScope?.throwIfAborted("awk"),n>t.maxIterations)throw new x(`awk: do-while loop exceeded maximum iterations (${t.maxIterations})`,"iterations",t.output);',
  ],
  [
    'if(i++,i>t.maxIterations)throw new x(`awk: for loop exceeded maximum iterations (${t.maxIterations})`,"iterations",t.output);',
    'if(i++,(i&255)===0&&t.executionScope?.throwIfAborted("awk"),i>t.maxIterations)throw new x(`awk: for loop exceeded maximum iterations (${t.maxIterations})`,"iterations",t.output);',
  ],
  [
    'if(n)for(let r of Object.keys(n)){if(t.vars[e.variable]=r,',
    'if(n){let fi=0;for(let r of Object.keys(n)){if((++fi&255)===0)t.executionScope?.throwIfAborted("awk");if(t.vars[e.variable]=r,',
  ],
  [
    'if(t.shouldExit||t.shouldNext||t.hasReturn)break}}async function KF(',
    'if(t.shouldExit||t.shouldNext||t.hasReturn)break}}}async function KF(',
  ],
  [
    'for(d.FILENAME=E,d.FNR=0,d.lines=O,d.lineIndex=-1,d.shouldNextFile=!1;d.lineIndex<O.length-1;){d.lineIndex++;let N=d.lineIndex;',
    'for(d.FILENAME=E,d.FNR=0,d.lines=O,d.lineIndex=-1,d.shouldNextFile=!1;d.lineIndex<O.length-1;){d.lineIndex++;if((d.lineIndex&255)===0)e.executionScope?.throwIfAborted("awk");let N=d.lineIndex;',
  ],
  [
    'catch(C){if(C instanceof we||C instanceof _e)throw C;let g=C instanceof Error?C.message:String(C),w=C instanceof x?x.EXIT_CODE:2;return{stdout:h.getOutput(),stderr:`awk: ${g}\n`,exitCode:w}}',
    'catch(C){if(C instanceof we||C instanceof _e)throw C;if(C instanceof x&&C.limitType==="time"){C.stdout=h.getOutput();throw C}let g=C instanceof Error?C.message:String(C),w=C instanceof x?x.EXIT_CODE:2;return{stdout:h.getOutput(),stderr:`awk: ${g}\n`,exitCode:w}}',
  ],
  // Discover `/home/.local/bin/<name>.wasm` on PATH when `<name>` is not a
  // builtin or granted tool verb.
  ['let l=`${o.startsWith("/")?o:t.fs.resolvePath(t.state.cwd,o)}/${e}`;if(await t.fs.exists(l))try{',
    'let l=`${o.startsWith("/")?o:t.fs.resolvePath(t.state.cwd,o)}/${e}`;' +
    'if(!await t.fs.exists(l)&&o==="/home/.local/bin"&&!e.endsWith(".wasm")&&await t.fs.exists(`${l}.wasm`))l=`${l}.wasm`;' +
    'if(await t.fs.exists(l))try{'],
  // Delegate `/home/.local/bin/*.wasm` binaries to the host WASI runner while
  // keeping regular shell scripts executable via the interpreter.
  ['async function OD(t,e,n,r,s){let i;try{i=await t.fs.readFile(e)}catch(l){return k(l),ee(`bash: ${e}: No such file or directory\n`,127)}',
    'async function OD(t,e,n,r,s){if(globalThis.__shenkoRunWasm){let w=await globalThis.__shenkoRunWasm(t,e,n,r);if(w)return w}' +
    'let i;try{i=await t.fs.readFile(e)}catch(l){return k(l),ee(`bash: ${e}: No such file or directory\n`,127)}'],
  // Release executionScope outputBytes when redirection routes stdout/stderr
  // to a file or /dev/null so batch file-writing loops never trip maxOutputSize.
  ['let B=(e.internalOutputAccounting?.stdout??0)+(e.internalOutputAccounting?.stderr??0),C=G(h.stdout),g=G(h.stderr),w=Math.min(C,B);h.internalOutputAccounting={stdout:w,stderr:Math.min(g,B-w)},t.executionScope.accountResult(h,"redirection")',
    'let B=(e.internalOutputAccounting?.stdout??0)+(e.internalOutputAccounting?.stderr??0),C=G(h.stdout),g=G(h.stderr),w=Math.min(C,B),z=Math.min(g,B-w),q=B-(w+z);q>0&&Rx(t.executionScope,q,"redirection"),h.internalOutputAccounting={stdout:w,stderr:z},t.executionScope.accountResult(h,"redirection")'],
  // sed: propagate -E/-r extendedRegex to address regexes (/pattern/) so
  // `sed -i -E '/^(A|B)=/ s/.../.../'` matches instead of silently no-oping,
  // and accept BSD empty-suffix `sed -i "" ...`.
  ['case Be.PATTERN:return this.advance(),{pattern:e.pattern||e.value};',
    'case Be.PATTERN:return this.advance(),{pattern:e.pattern||e.value,extendedRegex:this.extendedRegex};'],
  ['let o=Gf(Hf(i));return fe(o).test(r)',
    'let o=Gf(t.extendedRegex?i:Hf(i));return fe(o).test(r)'],
  ['else if(B==="-i"||B==="--in-place")o=!0;',
    'else if(B==="-i"||B==="--in-place"){o=!0;if(B==="-i"&&m+1<t.length&&t[m+1]==="")m++}'],
];
let text = readFileSync(file, "utf8");
for (const [from, to] of fixes) {
  if (text.split(from).length !== 2) throw new Error(`just-bash changed: ${from}`);
  text = text.replace(from, () => to);
}
writeFileSync(file, text);
