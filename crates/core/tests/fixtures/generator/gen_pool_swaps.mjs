import { createRequire } from 'module'; const require = createRequire('/tmp/solc/');
const fs = require('fs'); const path = require('path');
const { createVM } = await import('/tmp/solc/node_modules/@ethereumjs/vm/dist/esm/index.js');
const util = await import('/tmp/solc/node_modules/@ethereumjs/util/dist/esm/index.js');
const solc = require('solc07');
const root = '/tmp/v3core/';
const input = { language:'Solidity', sources:{'contracts/Harness.sol':{content:fs.readFileSync(root+'contracts/Harness.sol','utf8')}}, settings:{ optimizer:{enabled:true,runs:800}, outputSelection:{'*':{'*':['evm.bytecode.object','evm.methodIdentifiers']}} } };
const out = JSON.parse(solc.compile(JSON.stringify(input), { import: p => ({ contents: fs.readFileSync(root + path.normalize(p),'utf8') }) }));
for (const e of out.errors||[]) if (e.severity==='error') { console.error(e.formattedMessage); process.exit(1); }
const H = out.contracts['contracts/Harness.sol'].Harness, F = out.contracts['contracts/UniswapV3Factory.sol'].UniswapV3Factory;
const vm = await createVM({ evmOpts: { allowUnlimitedContractSize: true } });
const sender = util.createAddressFromString('0x00000000000000000000000000000000000000aa');
const word = (x) => { let v = BigInt(x); if (v < 0n) v = (1n<<256n) + v; return v.toString(16).padStart(64,'0'); };
const sgn = (h, bits) => { let v = BigInt('0x'+h); if (v >= (1n<<255n)) v -= (1n<<256n); return v; };
async function run(to, data) { const r = await vm.evm.runCall({ caller: sender, to, data: util.hexToBytes(data), gasLimit: 100_000_000n }); if (r.execResult.exceptionError) return null; return r; }
async function deploy(code, args='') { const r = await vm.evm.runCall({ caller: sender, data: util.hexToBytes('0x'+code+args), gasLimit: 100_000_000n }); if (r.execResult.exceptionError) throw new Error('deploy '+r.execResult.exceptionError.error); return r.createdAddress; }
const fa = await deploy(F.evm.bytecode.object);
const ha = await deploy(H.evm.bytecode.object, word(fa.toString()));
const call = async (sig, args) => { const r = await run(ha, '0x'+H.evm.methodIdentifiers[sig]+args.map(word).join('')); return r && util.bytesToHex(r.execResult.returnValue).slice(2).match(/.{64}/g) || (r ? [] : null); };
let s = 0x9e3779b97f4a7c15n; const rnd = () => { s = (s * 6364136223846793005n + 1442695040888963407n) & ((1n<<64n)-1n); return s; };
const rint = (lo, hi) => lo + Number(rnd() % BigInt(hi - lo + 1));
const tiers = [[500,10],[3000,60],[10000,200]];
const tickSqrt = async (t) => { const r = await run(ha, '0x'+H.evm.methodIdentifiers['state()']); return null; };
const cases = [];
let attempts = 0;
while (cases.length < 60 && attempts < 400) {
  attempts++;
  const [fee, sp] = tiers[rint(0,2)];
  const centre = rint(-200000, 200000);
  const t0 = Math.floor(centre / sp) * sp;
  const lowers = [], uppers = [], amts = [];
  for (let i = 0; i < 6; i++) {
    const lo = t0 - sp * rint(1, 400), hi = t0 + sp * rint(1, 400);
    lowers.push(lo); uppers.push(hi); amts.push(BigInt(rint(1, 1000)) * 10n**BigInt(rint(12, 20)));
  }
  // price at tick t0 (approx via JS then exact pool init via TickMath not needed: any sqrt works)
  const sqrtP = BigInt(Math.floor(Math.sqrt(Math.pow(1.0001, t0 + rint(0, sp-1))) * 2**48)) * (1n<<48n);
  if (!(await call('setup(uint24,uint160,int24[6],int24[6],uint128[6])', [fee, sqrtP, ...lowers, ...uppers, ...amts]))) continue;
  const st = await call('state()', []);
  const ticks = [];
  for (const t of [...new Set([...lowers, ...uppers])]) { const ti = await call('tickInfo(int24)', [t]); const g = BigInt('0x'+ti[0]); if (g > 0n) ticks.push({ tick: t, gross: g.toString(), net: sgn(ti[1]).toString() }); }
  const zfo = rint(0,1) === 1;
  const liq = BigInt('0x'+st[2]);
  const amt = (liq > 0n ? liq : 10n**18n) * BigInt(rint(1, 3000)) / 1000n + BigInt(rint(1, 1000000));
  const sw = await call('swap(bool,int256)', [zfo ? 1 : 0, amt]);
  if (!sw) continue;
  const a0 = sgn(sw[0]), a1 = sgn(sw[1]);
  const outAmt = zfo ? -a1 : -a0, usedIn = zfo ? a0 : a1;
  cases.push({ fee, tick_spacing: Number(sgn(st[3])), sqrt_price_x96: BigInt('0x'+st[0]).toString(), tick: Number(sgn(st[1])), liquidity: liq.toString(), ticks, zero_for_one: zfo, amount_in: amt.toString(), amount_used: usedIn.toString(), amount_out: outAmt.toString() });
}
const file = process.argv[2];
const j = JSON.parse(fs.readFileSync(file, 'utf8'));
j.v3_swaps = cases;
j.source = 'Uniswap v3-core TickMath/SwapMath and full UniswapV3Pool swaps (solc 0.7.6), and Aerodrome Pool.sol stable functions, all run in an EVM';
fs.writeFileSync(file, JSON.stringify(j));
console.log('v3 swap cases', cases.length, 'attempts', attempts, 'partial fills', cases.filter(c=>c.amount_used!==c.amount_in).length);
