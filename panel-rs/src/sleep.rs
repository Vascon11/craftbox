//! "Dormir quando vazio": depois de N minutos sem ninguém, o servidor é parado
//! e o painel assume a porta do jogo com um porteiro mínimo do protocolo do
//! Minecraft. Ping na lista só mostra "dormindo"; tentativa de entrar liga o
//! servidor e devolve um aviso pra pessoa tentar de novo. Também liga, no boot
//! da máquina, as instâncias marcadas com "ligar junto".
//!
//! Quem manda na porta: `ARMED`. Qualquer start/stop passa por [`release`],
//! que solta a porta na hora (o Minecraft não sobe se ela estiver ocupada).

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::json::{self, Map, Value};
use crate::{audit, ctx, integrations as intg, jsutil, obj, rcon, routes, runner, State};

static ARMED: LazyLock<Mutex<HashMap<String, TcpListener>>> = LazyLock::new(Default::default);
static RELEASED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
static WAKE: LazyLock<Mutex<Vec<(String, String)>>> = LazyLock::new(Default::default);
static HANDLERS: AtomicUsize = AtomicUsize::new(0);

const MAX_HANDLERS: usize = 32;
pub const DEFAULT_MINUTES: f64 = 15.0;

/// Solta a porta do serviço (chamado antes de qualquer start/stop).
pub fn release(service: &str) {
    ARMED.lock().unwrap().remove(service);
    RELEASED.lock().unwrap().insert(service.to_string());
}

pub fn is_asleep(service: &str) -> bool {
    ARMED.lock().unwrap().contains_key(service)
}

pub fn minutes_of(meta: &Map) -> f64 {
    meta.get("sleepMinutes").and_then(Value::as_f64).filter(|m| *m > 0.0).unwrap_or(DEFAULT_MINUTES)
}

// ---------------------------------------------------------------- protocolo

fn read_varint(r: &mut impl Read) -> Option<i32> {
    let mut v: i32 = 0;
    for i in 0..5 {
        let mut b = [0u8];
        r.read_exact(&mut b).ok()?;
        v |= ((b[0] & 0x7f) as i32) << (7 * i);
        if b[0] & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

fn write_varint(out: &mut Vec<u8>, v: i32) {
    let mut u = v as u32;
    loop {
        let b = (u & 0x7f) as u8;
        u >>= 7;
        out.push(if u != 0 { b | 0x80 } else { b });
        if u == 0 {
            break;
        }
    }
}

fn read_packet(s: &mut impl Read) -> Option<Vec<u8>> {
    let len = read_varint(s)?;
    if !(1..=2048).contains(&len) {
        return None;
    }
    let mut buf = vec![0; len as usize];
    s.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn read_string(r: &mut &[u8]) -> Option<String> {
    let len = read_varint(r)?;
    if len < 0 || len as usize > r.len() {
        return None;
    }
    let (a, b) = r.split_at(len as usize);
    *r = b;
    Some(String::from_utf8_lossy(a).into_owned())
}

fn send_json(s: &mut impl Write, body: &str) -> std::io::Result<()> {
    let mut p = vec![0u8]; // id do pacote
    write_varint(&mut p, body.len() as i32);
    p.extend_from_slice(body.as_bytes());
    let mut out = Vec::new();
    write_varint(&mut out, p.len() as i32);
    out.extend(p);
    s.write_all(&out)
}

/// Atende uma conexão. Devolve o nick quando alguém tentou ENTRAR.
fn attend(s: &mut TcpStream, motd: &str, max_players: i64, favicon: Option<String>) -> Option<String> {
    let hs = read_packet(s)?; // um ping antigo (0xFE) não passa daqui
    let mut r = &hs[..];
    if read_varint(&mut r)? != 0 {
        return None;
    }
    let protocol = read_varint(&mut r)?;
    read_string(&mut r)?; // endereço digitado
    r = r.get(2..)?; // porta
    match read_varint(&mut r)? {
        1 => {
            read_packet(s)?; // pedido de status
            let status = obj! {
                "version" => obj!{ "name" => "dormindo", "protocol" => protocol as f64 },
                "players" => obj!{ "max" => max_players as f64, "online" => 0.0 },
                "description" => obj!{ "text" => format!("{}\n§7Dormindo... entre para acordar", motd) },
                "favicon" => favicon.map(Value::from).unwrap_or(Value::Undef),
            };
            send_json(s, &json::stringify(&status)).ok()?;
            let ping = read_packet(s)?;
            let mut out = Vec::new();
            write_varint(&mut out, ping.len() as i32);
            out.extend(ping);
            let _ = s.write_all(&out);
            None
        }
        2 | 3 => {
            let login = read_packet(s)?;
            let mut r = &login[..];
            read_varint(&mut r)?;
            let nick: String = read_string(&mut r)?.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(16).collect();
            let aviso = obj! { "text" => "§eO servidor estava dormindo e já está acordando!\n\n§fEspere 1 minuto e entre de novo." };
            send_json(s, &json::stringify(&aviso)).ok()?;
            Some(nick)
        }
        _ => None,
    }
}

/// Primeira linha do MOTD do server.properties (formato do Java: \uXXXX, \n).
fn motd_line(raw: &str) -> String {
    let mut out = String::new();
    let mut it = raw.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => break,
            Some('u') => {
                let hex: String = it.by_ref().take(4).collect();
                out.extend(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32));
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

// ---------------------------------------------------------------- vigia

fn is_running(state: &str) -> bool {
    matches!(state, "active" | "activating" | "reloading")
}

fn instances(cfg: &Map) -> Vec<(ctx::Srv, Map)> {
    if !ctx::multi_enabled(cfg) {
        return Vec::new();
    }
    ctx::list_instance_ids(cfg)
        .iter()
        .map(|id| {
            let s = ctx::server_ctx(cfg, id);
            let meta = ctx::read_instance_meta(&s.dir);
            (s, meta)
        })
        .collect()
}

fn set_asleep(dir: &str, asleep: bool) {
    let mut meta = ctx::read_instance_meta(dir);
    if jsutil::truthy(meta.get("asleep")) != asleep {
        meta.insert("asleep", Value::Bool(asleep));
        ctx::write_instance_meta(dir, &meta);
    }
}

fn arm(st: &State, cfg: &Map, s: &ctx::Srv) -> bool {
    let props = ctx::read_props(&s.dir);
    let port = props.get("server-port").map(|v| jsutil::to_string(Some(v))).and_then(|p| p.trim().parse::<u16>().ok()).unwrap_or(25565);
    let Ok(l) = TcpListener::bind(("0.0.0.0", port)) else { return false };
    if l.set_nonblocking(true).is_err() {
        return false;
    }
    ARMED.lock().unwrap().insert(s.service.clone(), l);
    intg::maybe_start_tunnels(st.exec_runner, cfg, s); // o endereço público precisa continuar no ar
    true
}

fn uptime_secs() -> f64 {
    std::fs::read_to_string("/proc/uptime").ok().and_then(|t| t.split_whitespace().next()?.parse().ok()).unwrap_or(f64::MAX)
}

fn log(cfg: &Map, action: &str, detail: &str) {
    audit::audit(cfg, &audit::Who { ip: "-", user: "automático", server: "" }, action, detail);
}

fn accept_all(cfg: &Map) {
    let armed = ARMED.lock().unwrap();
    for (service, listener) in armed.iter() {
        while let Ok((mut conn, _)) = listener.accept() {
            if HANDLERS.load(Ordering::Relaxed) >= MAX_HANDLERS {
                continue;
            }
            let Some((s, _)) = instances(cfg).into_iter().find(|(s, _)| &s.service == service) else { continue };
            let props = ctx::read_props(&s.dir);
            let text = |k: &str| props.get(k).map(|v| jsutil::to_string(Some(v))).unwrap_or_default();
            let (motd, max) = (motd_line(&text("motd")), text("max-players").parse().unwrap_or(20));
            let service = service.clone();
            let favicon = crate::icon::data_url(&s.dir);
            HANDLERS.fetch_add(1, Ordering::Relaxed);
            std::thread::spawn(move || {
                let t = Some(Duration::from_secs(5));
                let _ = conn.set_nonblocking(false);
                let _ = conn.set_read_timeout(t);
                let _ = conn.set_write_timeout(t);
                if let Some(nick) = attend(&mut conn, &motd, max, favicon) {
                    WAKE.lock().unwrap().push((service, nick));
                }
                HANDLERS.fetch_sub(1, Ordering::Relaxed);
            });
        }
    }
}

pub fn spawn(st: Arc<State>) {
    std::thread::spawn(move || run(&st));
}

fn run(st: &State) {
    let exec = st.exec_runner;
    let every = std::env::var("CRAFTBOX_SLEEP_TICK_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(30u64);
    let every = Duration::from_secs(every.max(1));
    let cfg = st.cfg();

    // boot da máquina: liga quem está marcado (o modo container já faz o seu)
    let booted = !exec && uptime_secs() < 600.0;
    let mut pending_sleep: Vec<String> = Vec::new(); // dormiam antes do painel reiniciar
    for (s, meta) in instances(&cfg) {
        let running = is_running(&runner::svc_active_of(exec, &cfg, &s.service));
        if booted && jsutil::truthy(meta.get("autostart")) && !running {
            if runner::svc_action(exec, &cfg, "start", &s.service).is_ok_and(|r| r.code == 0) {
                intg::maybe_start_tunnels(exec, &cfg, &s);
                set_asleep(&s.dir, false);
                log(&cfg, "ligou-no-boot", &s.id);
            }
        } else if jsutil::truthy(meta.get("asleep")) && !running {
            pending_sleep.push(s.id.clone());
        }
    }

    let mut idle_since: HashMap<String, Instant> = HashMap::new();
    let mut stopping: HashSet<String> = HashSet::new();
    let mut last = Instant::now();
    let mut last_port = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(200));
        let cfg = st.cfg();
        accept_all(&cfg);

        let wakes: Vec<(String, String)> = WAKE.lock().unwrap().drain(..).collect();
        for (service, nick) in wakes {
            if !is_asleep(&service) {
                continue; // já está acordando
            }
            if let Some((s, _)) = instances(&cfg).into_iter().find(|(s, _)| s.service == service) {
                if runner::svc_action(exec, &cfg, "start", &service).is_ok_and(|r| r.code == 0) {
                    intg::maybe_start_tunnels(exec, &cfg, &s);
                    set_asleep(&s.dir, false);
                    log(&cfg, "acordou", &format!("{} (por {})", s.id, nick));
                }
            }
        }

        // ligado por fora (systemctl): solta a porta antes de o Minecraft chegar nela
        if last_port.elapsed() >= Duration::from_secs(2) {
            last_port = Instant::now();
            let armed: Vec<String> = ARMED.lock().unwrap().keys().cloned().collect();
            for service in armed {
                if is_running(&runner::svc_active_of(exec, &cfg, &service)) {
                    release(&service);
                }
            }
        }

        if last.elapsed() < every {
            continue;
        }
        last = Instant::now();
        for (s, meta) in instances(&cfg) {
            let state = runner::svc_active_of(exec, &cfg, &s.service);
            if RELEASED.lock().unwrap().remove(&s.service) {
                stopping.remove(&s.id);
                pending_sleep.retain(|id| id != &s.id);
                idle_since.remove(&s.id);
            }
            if is_asleep(&s.service) {
                continue;
            }
            let wanted = jsutil::truthy(meta.get("sleepWhenEmpty"));
            if stopping.contains(&s.id) || pending_sleep.contains(&s.id) {
                // só toma a porta depois que o Minecraft terminou de salvar e saiu
                if !wanted {
                    stopping.remove(&s.id);
                    pending_sleep.retain(|id| id != &s.id);
                    set_asleep(&s.dir, false);
                } else if matches!(state.as_str(), "inactive" | "failed") && arm(st, &cfg, &s) {
                    stopping.remove(&s.id);
                    pending_sleep.retain(|id| id != &s.id);
                    set_asleep(&s.dir, true);
                    log(&cfg, "adormeceu", &s.id);
                }
                continue;
            }
            if jsutil::truthy(meta.get("asleep")) {
                set_asleep(&s.dir, false); // alguém ligou ou desligou na mão
            }
            // só conta tempo vazio quando o RCON responde: subindo/salvando não vale
            let empty = wanted
                && state == "active"
                && rcon::command(&cfg, &s, "list").ok().and_then(|l| rcon::parse_players(&l)).is_some_and(|(on, _)| on == 0.0);
            if !empty {
                idle_since.remove(&s.id);
                continue;
            }
            let since = *idle_since.entry(s.id.clone()).or_insert_with(Instant::now);
            if since.elapsed().as_secs_f64() >= minutes_of(&meta) * 60.0 && routes::graceful_stop(exec, &cfg, &s).code == 0 {
                RELEASED.lock().unwrap().remove(&s.service); // foi o próprio vigia que parou
                idle_since.remove(&s.id);
                stopping.insert(s.id.clone());
            }
        }
    }
}

/// Estado pra aba Configuração.
pub fn settings(cfg: &Map, s: &ctx::Srv) -> Value {
    let meta = ctx::read_instance_meta(&s.dir);
    obj! {
        "supported" => ctx::multi_enabled(cfg),
        "sleep" => jsutil::truthy(meta.get("sleepWhenEmpty")),
        "minutes" => minutes_of(&meta),
        "autostart" => jsutil::truthy(meta.get("autostart")),
        "asleep" => is_asleep(&s.service),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write_varint(&mut out, body.len() as i32);
        out.extend_from_slice(body);
        out
    }

    fn talk(next: u8, second: &[u8]) -> (Option<String>, String) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let (second, next) = (second.to_vec(), next);
        let client = std::thread::spawn(move || {
            let mut c = TcpStream::connect(addr).unwrap();
            let mut hs = vec![0u8];
            write_varint(&mut hs, 767);
            hs.extend([1, b'x', 0x63, 0xdd, next]);
            c.write_all(&packet(&hs)).unwrap();
            c.write_all(&packet(&second)).unwrap();
            let reply = read_packet(&mut c).unwrap();
            if next == 1 {
                c.write_all(&packet(&[1, 0, 0, 0, 0, 0, 0, 0, 7])).unwrap();
                assert_eq!(read_packet(&mut c).unwrap(), [1, 0, 0, 0, 0, 0, 0, 0, 7]);
            }
            let mut r = &reply[1..];
            read_string(&mut r).unwrap()
        });
        let (mut conn, _) = l.accept().unwrap();
        let nick = attend(&mut conn, "Meu server", 10, None);
        (nick, client.join().unwrap())
    }

    #[test]
    fn status_nao_acorda() {
        let (nick, body) = talk(1, &[0]);
        assert_eq!(nick, None);
        assert!(body.contains("\"protocol\":767") && body.contains("Dormindo"), "{body}");
    }

    #[test]
    fn login_acorda_e_avisa() {
        let (nick, body) = talk(2, &[0, 5, b'S', b't', b'e', b'v', b'e']);
        assert_eq!(nick.as_deref(), Some("Steve"));
        assert!(body.contains("acordando"), "{body}");
    }

    #[test]
    fn motd_do_java() {
        assert_eq!(motd_line("\\u00A7aOi\\: tudo\\nsegunda"), "§aOi: tudo");
    }
}
