import { createRequire } from 'module'; const require = createRequire('/tmp/solc/');
const fs = require('fs');
const { createVM } = await import('/tmp/solc/node_modules/@ethereumjs/vm/dist/esm/index.js');
const util = await import('/tmp/solc/node_modules/@ethereumjs/util/dist/esm/index.js');
function compile(solc, file, name) {
  const input = { language:'Solidity', sources:{[file]:{content:fs.readFileSync(file,'utf8')}}, settings:{ optimizer:{enabled:true,runs:200}, outputSelection:{'*':{'*':['evm.bytecode.object','evm.methodIdentifiers']}} } };
  const out = JSON.parse(solc.compile(JSON.stringify(input), { import: p => ({ contents: fs.readFileSync(p,'utf8') }) }));
  for (const e of out.errors||[]) if (e.severity==='error') { console.error(e.formattedMessage); process.exit(1); }
  return out.contracts[file][name];
}
const v3c = compile(require('solc07'), '/tmp/diff/V3Diff.sol', 'V3Diff');
const stc = compile(require('solc'), '/tmp/diff/StableDiff.sol', 'StableDiff');
const vm = await createVM();
const sender = util.createAddressFromString('0x00000000000000000000000000000000000000aa');
async function deploy(c) { const r = await vm.evm.runCall({ caller: sender, data: util.hexToBytes('0x'+c.evm.bytecode.object), gasLimit: 30_000_000n }); if (r.execResult.exceptionError) throw r.execResult.exceptionError; return r.createdAddress; }
const v3a = await deploy(v3c), sta = await deploy(stc);
const word = (x) => { let v = BigInt(x); if (v < 0n) v = (1n<<256n) + v; return v.toString(16).padStart(64,'0'); };
async function call(addr, c, sig, args) {
  const data = '0x' + c.evm.methodIdentifiers[sig] + args.map(word).join('');
  const r = await vm.evm.runCall({ caller: sender, to: addr, data: util.hexToBytes(data), gasLimit: 30_000_000n });
  if (r.execResult.exceptionError) return null;
  const hex = util.bytesToHex(r.execResult.returnValue).slice(2);
  return hex.match(/.{64}/g).map(w => BigInt('0x'+w).toString());
}
// deterministic PRNG
let s = 0x12345678n; const rnd = () => { s = (s * 6364136223846793005n + 1442695040888963407n) & ((1n<<64n)-1n); return s; };
const rint = (lo, hi) => lo + Number(rnd() % BigInt(hi - lo + 1));
const rbig = (digitsLo, digitsHi) => { const d = rint(digitsLo, digitsHi); let v = 0n; for (let i=0;i<d;i++) v = v*10n + BigInt(rint(i===0?1:0,9)); return v; };

const ticks = [];
for (let i = 0; i < 300; i++) { const t = i < 3 ? [-887272, 0, 887272][i] : rint(-887272, 887272); ticks.push({ tick: t, sqrt: (await call(v3a, v3c, 'tick(int24)', [t]))[0] }); }

const steps = [];
const fees = [100, 500, 2500, 3000, 10000];
while (steps.length < 400) {
  const t0 = rint(-600000, 600000), t1 = t0 + rint(-30000, 30000);
  if (t1 < -887272 || t1 > 887272 || t1 === t0) continue;
  const cur = (await call(v3a, v3c, 'tick(int24)', [t0]))[0];
  const tgt = (await call(v3a, v3c, 'tick(int24)', [t1]))[0];
  const liq = rbig(1, 26) % (1n<<128n);
  const rem = rbig(1, 34);
  const fee = fees[rint(0, fees.length-1)];
  const r = await call(v3a, v3c, 'step(uint160,uint160,uint128,int256,uint24)', [cur, tgt, liq, rem, fee]);
  steps.push({ current: cur, target: tgt, liquidity: liq.toString(), remaining: rem.toString(), fee, result: r && { sqrt_next: r[0], amount_in: r[1], amount_out: r[2], fee_amount: r[3] } });
}

const stable = [];
const decs = [[6,18],[18,6],[6,6],[18,18],[8,18],[6,8]];
for (let i = 0; i < 400; i++) {
  const [d0, d1] = decs[rint(0, decs.length-1)];
  const human0 = rbig(3, 9), skew = BigInt(rint(50, 200));
  const r0 = human0 * 10n**BigInt(d0);
  const r1 = human0 * skew / 100n * 10n**BigInt(d1);
  const zfo = rint(0,1) === 1;
  const rin = zfo ? r0 : r1;
  const amt = rin * BigInt(rint(1, 5000)) / 10000n + BigInt(rint(0, 1000));
  const r = await call(sta, stc, 'quote(uint256,uint256,uint256,uint8,uint8,bool)', [amt, r0, r1, d0, d1, zfo ? 1 : 0]);
  stable.push({ amount_in: amt.toString(), reserve0: r0.toString(), reserve1: r1.toString(), decimals0: d0, decimals1: d1, zero_for_one: zfo, out: r && r[0] });
}
fs.writeFileSync(process.argv[2], JSON.stringify({ source: 'Uniswap v3-core TickMath/SwapMath (solc 0.7.6) and Aerodrome Pool.sol stable functions, run in an EVM', ticks, steps, stable }, null, 0));
console.log('ticks', ticks.length, 'steps', steps.length, 'null steps', steps.filter(s=>!s.result).length, 'stable', stable.length, 'null stable', stable.filter(s=>s.out===null).length);
