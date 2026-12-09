//! Senha de convite: instala o mod/plugin Convite (projeto separado) no servidor
//! selecionado, edita a senha e monta o zip que os amigos recebem. O Convite relê
//! a config a cada login, então trocar a senha não pede reinício.

use crate::content::{self, detect_loader, detect_mc_version, gh_latest_asset, is_mods_like};
use crate::ctx::{self, Srv};
use crate::json::{self, Map, Value};
use crate::{jsutil, net, obj, zipw};

const REPO: &str = "Vascon11/convite";

/// Começo do nome do .jar (sem a versão do Convite) pra cada combinação suportada. Os jars aceitam só a versão exata
/// do Minecraft: instalar o errado derruba o servidor no boot.
fn jar_for(loader: &str, mc: &str) -> Option<&'static str> {
    match (loader, mc) {
        ("neoforge", "1.21.1") => Some("convite-neoforge-1.21.1-"),
        ("neoforge", "26.4") => Some("convite-neoforge-26.4-"),
        ("paper", "26.4") => Some("convite-paper-26.4-"),
        _ => None,
    }
}

const SUPPORTED: &str = "NeoForge 1.21.1, NeoForge 26.4 e Paper 26.4";

struct Target {
    loader: String,
    mc: String,
    jar: &'static str,
    folder: String,
    config: String,
}

fn target(cfg: &Map, s: &Srv) -> Result<Target, String> {
    let loader = detect_loader(cfg, s);
    let mc = detect_mc_version(cfg, s).unwrap_or_else(|| "?".into());
    let jar = jar_for(&loader, &mc)
        .ok_or_else(|| format!("o Convite não tem versão pra {} {}. Funciona em {}.", loader, mc, SUPPORTED))?;
    let folder = jsutil::path_join(&[&s.dir, if is_mods_like(&loader) { "mods" } else { "plugins" }]);
    let config = if loader == "paper" {
        jsutil::path_join(&[&s.dir, "plugins", "Convite", "config.yml"])
    } else {
        jsutil::path_join(&[&s.dir, "config", "convite-servidor.json"])
    };
    Ok(Target { loader, mc, jar, folder, config })
}

/// .jars ativos do Convite na pasta (qualquer versão)
fn active_jars(folder: &str) -> Vec<String> {
    std::fs::read_dir(folder)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("convite-") && n.ends_with(".jar"))
                .collect()
        })
        .unwrap_or_default()
}

fn unquote(v: &str) -> String {
    let v = v.trim();
    if v.starts_with('"') {
        if let Ok(Value::Str(s)) = json::parse(v) {
            return s;
        }
    }
    if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        return v[1..v.len() - 1].replace("''", "'");
    }
    v.to_string()
}

fn string_map(v: &Value) -> Vec<(String, String)> {
    match v {
        Value::Obj(m) => m.iter().map(|(k, v)| (k.clone(), jsutil::to_string_or_empty(Some(v)))).collect(),
        _ => Vec::new(),
    }
}

type Passwords = (String, Vec<(String, String)>);

/// Lê o config.yml do plugin, tanto no formato que o painel grava quanto no do Bukkit.
fn parse_yaml(text: &str) -> Passwords {
    let mut senha = String::new();
    let mut per_nick = Vec::new();
    let mut in_block = false;
    for line in text.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if line.starts_with(' ') {
            if in_block {
                if let Some((k, v)) = line.trim().split_once(':') {
                    per_nick.push((unquote(k), unquote(v)));
                }
            }
            continue;
        }
        in_block = false;
        if let Some(v) = line.strip_prefix("senha:") {
            senha = unquote(v);
        } else if let Some(v) = line.strip_prefix("senhas-por-nick:") {
            match v.trim() {
                "" => in_block = true,
                inline => per_nick = json::parse(inline).map(|j| string_map(&j)).unwrap_or_default(),
            }
        }
    }
    (senha, per_nick)
}

fn read_passwords(t: &Target) -> Passwords {
    let Ok(text) = std::fs::read_to_string(&t.config) else {
        return Default::default();
    };
    if t.loader == "paper" {
        return parse_yaml(&text);
    }
    let v = json::parse(&text).unwrap_or(Value::Null);
    (
        jsutil::to_string_or_empty(v.get("senha")),
        v.get("senhasPorNick").map(string_map).unwrap_or_default(),
    )
}

fn write_passwords(t: &Target, senha: &str, per_nick: &[(String, String)]) -> Result<(), String> {
    let mut m = Map::new();
    for (k, v) in per_nick {
        m.insert(k.clone(), Value::Str(v.clone()));
    }
    let text = if t.loader == "paper" {
        // JSON é YAML válido: aspas e escapes saem certos sem biblioteca
        format!(
            "senha: {}\nsenhas-por-nick: {}\n",
            json::stringify(&Value::Str(senha.into())),
            json::stringify(&Value::Obj(m))
        )
    } else {
        json::stringify_pretty(&obj! { "senha" => senha.to_string(), "senhasPorNick" => Value::Obj(m) })
    };
    if let Some(dir) = std::path::Path::new(&t.config).parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(&t.config, text).map_err(|e| format!("não consegui gravar a senha: {}", e))
}

fn random_password() -> String {
    crate::crypto::random_hex(8)
}

pub fn status(cfg: &Map, s: &Srv) -> Value {
    let t = match target(cfg, s) {
        Ok(t) => t,
        Err(e) => return obj! { "supported" => false, "reason" => e },
    };
    let (senha, per_nick) = read_passwords(&t);
    let mut m = Map::new();
    for (k, v) in per_nick {
        m.insert(k, Value::Str(v));
    }
    obj! {
        "supported" => true,
        "loader" => t.loader.clone(),
        "mc" => t.mc.clone(),
        "installed" => !active_jars(&t.folder).is_empty(),
        "password" => senha,
        "perNick" => Value::Obj(m),
        "whitelist" => jsutil::to_string_or_empty(ctx::read_props(&s.dir).get("white-list")) == "true",
        "clientMod" => is_mods_like(&t.loader),
    }
}

/// `CRAFTBOX_CONVITE_DIR` aponta uma pasta com os jars (teste ou máquina sem
/// internet); sem ela, vem da última release no GitHub.
fn fetch_jar(prefix: &str, folder: &str) -> Result<(String, String), String> {
    let matches = |n: &str| n.starts_with(prefix) && n.ends_with(".jar");
    if let Ok(dir) = std::env::var("CRAFTBOX_CONVITE_DIR") {
        let name = std::fs::read_dir(&dir)
            .map_err(|e| e.to_string())?
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| matches(n))
            .max()
            .ok_or_else(|| format!("não achei {}*.jar em {}", prefix, dir))?;
        let part = jsutil::path_join(&[folder, &format!("{}.part", name)]);
        std::fs::copy(jsutil::path_join(&[&dir, &name]), &part).map_err(|e| e.to_string())?;
        return Ok((name, part));
    }
    let url = gh_latest_asset(REPO, matches)?;
    let name = jsutil::path_basename(&url);
    let part = jsutil::path_join(&[folder, &format!("{}.part", name)]);
    net::download(&url, &part)?;
    Ok((name, part))
}

pub fn enable(cfg: &Map, s: &Srv) -> Result<Value, String> {
    let t = target(cfg, s)?;
    content::content_folder(s, &t.loader);
    // só mexe no que já existe depois que o jar novo chegou inteiro
    let (name, part) = fetch_jar(t.jar, &t.folder)?;
    let dest = jsutil::path_join(&[&t.folder, &name]);
    for old in active_jars(&t.folder) {
        let _ = std::fs::remove_file(jsutil::path_join(&[&t.folder, &old]));
    }
    std::fs::rename(&part, &dest).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(format!("{}.disabled", dest));
    let (senha, per_nick) = read_passwords(&t);
    if senha.trim().is_empty() {
        write_passwords(&t, &random_password(), &per_nick)?;
    }
    Ok(status(cfg, s))
}

pub fn disable(cfg: &Map, s: &Srv) -> Result<Value, String> {
    let t = target(cfg, s)?;
    for jar in active_jars(&t.folder) {
        let path = jsutil::path_join(&[&t.folder, &jar]);
        std::fs::rename(&path, format!("{}.disabled", path)).map_err(|e| e.to_string())?;
    }
    Ok(status(cfg, s))
}

fn valid_password(p: &str) -> Result<String, String> {
    let p = p.trim();
    if p.chars().count() < 4 || p.chars().count() > 128 || p.chars().any(char::is_control) {
        return Err("a senha precisa ter de 4 a 128 caracteres".into());
    }
    Ok(p.to_string())
}

pub fn save(cfg: &Map, s: &Srv, password: &str, per_nick: Option<&Value>) -> Result<Value, String> {
    let t = target(cfg, s)?;
    let senha = valid_password(password)?;
    let mut list = Vec::new();
    for (nick, pass) in per_nick.map(string_map).unwrap_or_default() {
        if nick.is_empty() || nick.len() > 16 || !nick.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(format!("nick inválido: {}", nick));
        }
        list.push((nick, valid_password(&pass)?));
    }
    write_passwords(&t, &senha, &list)?;
    Ok(status(cfg, s))
}

/// Endereços separados por vírgula, descartando o que não parece endereço.
fn clean_addresses(raw: &str) -> Vec<Value> {
    raw.split([',', '\n', ' '])
        .map(str::trim)
        .filter(|a| !a.is_empty() && a.len() <= 255)
        .filter(|a| a.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b)))
        .take(10)
        .map(|a| Value::Str(a.to_string()))
        .collect()
}

/// Zip pros amigos: o mod e a config já preenchida, pra extrair na pasta da instância.
pub fn client_zip(cfg: &Map, s: &Srv, addresses: &str) -> Result<(std::fs::File, u64), (u16, String)> {
    let t = target(cfg, s).map_err(|e| (400, e))?;
    if !is_mods_like(&t.loader) {
        return Err((400, "no Paper os amigos não instalam nada: é só passar a senha".into()));
    }
    let jar = active_jars(&t.folder).into_iter().next().ok_or((400, "ative o Convite primeiro".to_string()))?;
    let addresses = clean_addresses(addresses);
    if addresses.is_empty() {
        return Err((400, "informe pelo menos um endereço do servidor".into()));
    }
    let (senha, _) = read_passwords(&t);
    let client = json::stringify_pretty(&obj! {
        "nome" => s.name_str(), "enderecos" => Value::Arr(addresses), "senha" => senha,
    });
    let readme = format!(
        "Convite do servidor \"{}\"\r\n\r\n\
1. Tenha uma instância Minecraft {} com NeoForge (e os mods do servidor).\r\n\
2. Extraia este zip na pasta .minecraft da instância (vão pras pastas mods e config).\r\n\
3. No menu principal, clique em \"Entrar\".\r\n\r\n\
Não repasse este arquivo: ele tem a senha do servidor.\r\n",
        s.name_str(),
        t.mc
    );
    let jar_path = jsutil::path_join(&[&t.folder, &jar]);
    let tmp = std::env::temp_dir().join(format!("craftbox-convite-{}.zip", crate::crypto::random_hex(6)));
    let res = (|| -> std::io::Result<std::fs::File> {
        let mut out = std::fs::File::create(&tmp)?;
        let entries = [
            ("LEIA-ME.txt".to_string(), zipw::Source::Bytes(readme.as_bytes())),
            ("config/convite-cliente.json".to_string(), zipw::Source::Bytes(client.as_bytes())),
            (format!("mods/{}", jar), zipw::Source::Path(&jar_path)),
        ];
        zipw::write_stored(&mut out, &entries)?;
        std::fs::File::open(&tmp)
    })();
    let _ = std::fs::remove_file(&tmp); // o arquivo aberto continua legível até fechar
    let f = res.map_err(|e| (500, format!("não consegui montar o zip: {}", e)))?;
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    Ok((f, size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_versions() {
        assert_eq!(jar_for("neoforge", "1.21.1"), Some("convite-neoforge-1.21.1-"));
        assert_eq!(jar_for("paper", "26.4"), Some("convite-paper-26.4-"));
        assert_eq!(jar_for("neoforge", "1.21"), None);
        assert_eq!(jar_for("forge", "1.20.1"), None);
        assert_eq!(jar_for("paper", "1.21.1"), None);
    }

    #[test]
    fn yaml_both_styles() {
        let (s, n) = parse_yaml("senha: \"a\\\"b\"\nsenhas-por-nick: {\"Dono\":\"x y\"}\n");
        assert_eq!((s.as_str(), n), ("a\"b", vec![("Dono".to_string(), "x y".to_string())]));
        let (s, n) = parse_yaml("# c\nsenha: abc123\nsenhas-por-nick:\n  Dono: 'it''s'\n");
        assert_eq!((s.as_str(), n), ("abc123", vec![("Dono".to_string(), "it's".to_string())]));
    }

    #[test]
    fn addresses_are_filtered() {
        let got = clean_addresses("192.168.1.10:25566, x.tun.ply.gg,\"bad\"");
        assert_eq!(got.len(), 2);
    }
}
