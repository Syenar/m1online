// m1online relay server (Bun). Matches players into rooms, hands out virtual LAN
// addresses (10.77.0.N), tells peers about each other so they can hole-punch a direct
// path, and forwards game packets for anyone who can't connect directly.
//
//   bun relay.ts [--port 27777]
//
// Wire format: see hook/src/proto.rs. All integers are big-endian.

const JOIN = 0x01, WELCOME = 0x02, PEERS = 0x03, KEEPALIVE = 0x04, ERROR = 0x05;
const DATA_OUT = 0x10, DATA_IN = 0x11;
const MAGIC = "M1O1";
const CLIENT_TIMEOUT_MS = 20_000;
const MAX_PLAYERS = 8;

const argPort = process.argv.indexOf("--port");
const PORT = Number(argPort > 0 ? process.argv[argPort + 1] : process.env.M1ONLINE_PORT ?? 27777);

type Client = {
  key: string; // "ip:port" as seen by the relay
  ip: string;
  port: number;
  room: Room;
  vip: number;
  token: number;
  name: string;
  lanIp: number[];
  lanPort: number;
  lastSeen: number;
  bytes: number;
};
type Room = { code: string; secret: number; members: Map<number, Client> };

const rooms = new Map<string, Room>();
const byAddr = new Map<string, Client>();
const byToken = new Map<number, Client>();

const rand32 = () => crypto.getRandomValues(new Uint32Array(1))[0]!;
const log = (...a: unknown[]) => console.log(new Date().toISOString(), ...a);

function ipBytes(ip: string): number[] {
  const m = ip.replace(/^::ffff:/, "").split(".").map(Number);
  return m.length === 4 && m.every((n) => n >= 0 && n <= 255) ? m : [0, 0, 0, 0];
}

class W {
  b: number[] = [];
  u8(v: number) { this.b.push(v & 0xff); return this; }
  u16(v: number) { this.b.push((v >> 8) & 0xff, v & 0xff); return this; }
  u32(v: number) { this.b.push((v >>> 24) & 0xff, (v >>> 16) & 0xff, (v >>> 8) & 0xff, v & 0xff); return this; }
  bytes(a: ArrayLike<number>) { for (let i = 0; i < a.length; i++) this.b.push(a[i]!); return this; }
  str(s: string) { const e = new TextEncoder().encode(s).slice(0, 32); return this.u8(e.length).bytes(e); }
  done() { return new Uint8Array(this.b); }
}

function peerList(w: W, room: Room) {
  w.u8(room.members.size);
  for (const c of room.members.values()) {
    w.u8(c.vip).bytes(ipBytes(c.ip)).u16(c.port).bytes(c.lanIp).u16(c.lanPort).str(c.name);
  }
}

function send(c: { ip: string; port: number }, data: Uint8Array) {
  sock.send(data, c.port, c.ip);
}

function broadcastPeers(room: Room) {
  const w = new W().u8(PEERS);
  peerList(w, room);
  const pkt = w.done();
  for (const c of room.members.values()) send(c, pkt);
}

function welcome(c: Client) {
  const w = new W().u8(WELCOME).u8(c.vip).u32(c.token).u32(c.room.secret);
  peerList(w, c.room);
  send(c, w.done());
}

function removeClient(c: Client, why: string) {
  byAddr.delete(c.key);
  byToken.delete(c.token);
  c.room.members.delete(c.vip);
  log(`leave  ${c.name} (${c.key}) room ${c.room.code} vip ${c.vip}: ${why}`);
  if (c.room.members.size === 0) rooms.delete(c.room.code);
  else broadcastPeers(c.room);
}

function onJoin(buf: Uint8Array, ip: string, port: number) {
  const dec = new TextDecoder();
  if (dec.decode(buf.subarray(1, 5)) !== MAGIC) return;
  let o = 5;
  const rl = buf[o++]!; const code = dec.decode(buf.subarray(o, o + rl)).toUpperCase(); o += rl;
  const nl = buf[o++]!; const name = dec.decode(buf.subarray(o, o + nl)) || "Player"; o += nl;
  if (o + 6 > buf.length || !code) return;
  const lanIp = Array.from(buf.subarray(o, o + 4)); const lanPort = (buf[o + 4]! << 8) | buf[o + 5]!;
  const key = `${ip}:${port}`;

  const existing = byAddr.get(key);
  if (existing && existing.room.code === code) { existing.lastSeen = Date.now(); welcome(existing); return; }
  if (existing) removeClient(existing, "switched room");

  let room = rooms.get(code);
  if (!room) { room = { code, secret: rand32(), members: new Map() }; rooms.set(code, room); }
  if (room.members.size >= MAX_PLAYERS) { send({ ip, port }, new W().u8(ERROR).bytes(new TextEncoder().encode("room full")).done()); return; }
  let vip = 1;
  while (room.members.has(vip)) vip++;
  const c: Client = { key, ip: ip.replace(/^::ffff:/, ""), port, room, vip, token: rand32(), name, lanIp, lanPort, lastSeen: Date.now(), bytes: 0 };
  room.members.set(vip, c);
  byAddr.set(key, c);
  byToken.set(c.token, c);
  log(`join   ${name} (${key}) room ${code} vip 10.77.0.${vip}`);
  welcome(c);
  broadcastPeers(room);
}

function clientFor(buf: Uint8Array, ip: string, port: number): Client | undefined {
  if (buf.length < 5) return;
  const token = ((buf[1]! << 24) | (buf[2]! << 16) | (buf[3]! << 8) | buf[4]!) >>> 0;
  const c = byToken.get(token);
  if (!c || c.key !== `${ip}:${port}`) {
    send({ ip, port }, new W().u8(ERROR).bytes(new TextEncoder().encode("rejoin")).done());
    return;
  }
  c.lastSeen = Date.now();
  return c;
}

const sock = await Bun.udpSocket({
  port: PORT,
  socket: {
    data(_s, data, port, ip) {
      const buf = new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
      if (buf.length === 0) return;
      switch (buf[0]) {
        case JOIN: onJoin(buf, ip, port); break;
        case KEEPALIVE: { const c = clientFor(buf, ip, port); if (c) send(c, new Uint8Array([KEEPALIVE])); break; }
        case DATA_OUT: {
          const c = clientFor(buf, ip, port);
          if (!c || buf.length < 10) return;
          const dst = buf[5]!;
          // rewrite header: [DATA_IN][src vip][src port][dst port][payload]
          const out = new Uint8Array(buf.length - 4);
          out[0] = DATA_IN; out[1] = c.vip; out.set(buf.subarray(6), 2);
          c.bytes += buf.length;
          if (dst === 255) { for (const m of c.room.members.values()) if (m !== c) send(m, out); }
          else { const m = c.room.members.get(dst); if (m) send(m, out); }
          break;
        }
      }
    },
  },
});

setInterval(() => {
  const now = Date.now();
  for (const c of [...byAddr.values()]) if (now - c.lastSeen > CLIENT_TIMEOUT_MS) removeClient(c, "timed out");
}, 5000);

log(`m1online relay listening on udp/${sock.port}`);
