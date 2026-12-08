//! SuporteMV: integração com o painel da equipe (site MavenHub, rota /painel).
//!
//! O painel recebe o sinal de vida (`/api/heartbeat`) e as informações da
//! máquina (`/api/sysinfo`) no próprio site. Este módulo junta o que o RustDesk
//! padrão não manda:
//! - código do cliente, lido do nome do instalador (`SuporteMV-cliente-ABCD2345.exe`);
//! - discos, placas de rede, programas instalados e IPv4 público (no sysinfo);
//! - uso de CPU, RAM e disco e a senha de uso único (no heartbeat);
//! - execução dos comandos do painel que chegam na resposta do heartbeat
//!   (reiniciar, limpar temporários, mensagem na tela, receber arquivo), com o
//!   resultado mandado em `/api/comando`;
//! - contador de páginas das impressoras USB (log de impressão do Windows), só
//!   quando o painel liga para o cliente, mandado em `/api/impressoes`.
//!
//! Contrato completo em `docs/painel-suportemv.md` do repositório do site.

use hbb_common::{
    config::Config,
    sysinfo::{DiskKind, Disks, System},
};
use serde_json::{json, Value};

/// Endereço do site que recebe heartbeat e sysinfo. Tem que ser o `www`:
/// o domínio sem `www` responde 301, e POST redirecionado perde o corpo.
pub const API_SERVER: &str = "https://www.mavenhub.com.br";

/// Opção onde fica guardado o código do cliente depois da instalação.
pub const OPTION_CLIENTE: &str = "suportemv-cliente";

/// Senha de uso único que aparece na tela do SuporteMV, para a equipe copiar no
/// painel. Vazia quando a máquina está configurada para aceitar só a senha
/// permanente. Só tem valor no processo do servidor (onde roda o heartbeat).
pub fn senha_uso_unico() -> String {
    use hbb_common::password_security as senha;
    if senha::temporary_enabled() {
        senha::temporary_password()
    } else {
        String::new()
    }
}

/// Endereço base para heartbeat/sysinfo: o `api-server` configurado à mão
/// (ou vindo do nome do .exe) tem prioridade; senão, o site.
pub fn api_server() -> String {
    #[cfg(windows)]
    if let Ok(lic) = crate::platform::windows::get_license_from_exe_name() {
        if !lic.api.is_empty() {
            return lic.api.trim_end_matches('/').to_owned();
        }
    }
    let api = Config::get_option("api-server");
    if !api.trim().is_empty() {
        return api.trim().trim_end_matches('/').to_owned();
    }
    API_SERVER.to_owned()
}

/// Extrai o código do cliente de um nome de arquivo como
/// `SuporteMV-cliente-ABCD2345.exe` ou `SuporteMV-cliente-ABCD2345 (1).exe`.
pub fn parse_cliente(nome: &str) -> Option<String> {
    let nome = nome.rsplit(['/', '\\']).next().unwrap_or(nome);
    let lower = nome.to_ascii_lowercase();
    let inicio = lower.find("cliente-")? + "cliente-".len();
    let codigo: String = nome[inicio..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_uppercase();
    if (6..=16).contains(&codigo.len()) {
        Some(codigo)
    } else {
        None
    }
}

/// Código do cliente no nome do executável em uso (instalador baixado do painel).
pub fn cliente_do_exe() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    parse_cliente(exe.file_name()?.to_str()?)
}

/// Código do cliente desta máquina: o do .exe em uso (rodando sem instalar)
/// ou o que foi guardado na instalação.
pub fn cliente() -> String {
    cliente_do_exe().unwrap_or_else(|| Config::get_option(OPTION_CLIENTE))
}

/// Guarda o código do cliente do instalador na configuração. Chamado na
/// instalação: a configuração do usuário é copiada depois para o serviço.
pub fn guardar_cliente_do_exe() {
    if let Some(codigo) = cliente_do_exe() {
        if Config::get_option(OPTION_CLIENTE) != codigo {
            hbb_common::log::info!("SuporteMV: cliente {codigo} vindo do instalador");
            Config::set_option(OPTION_CLIENTE.to_owned(), codigo);
        }
    }
}

fn gb(bytes: u64) -> f64 {
    (bytes as f64 / 1024f64.powi(3) * 10.0).round() / 10.0
}

fn pct(v: f64) -> f64 {
    (v.clamp(0.0, 100.0) * 10.0).round() / 10.0
}

fn discos_validos(disks: &Disks) -> impl Iterator<Item = &hbb_common::sysinfo::Disk> {
    // ignora pendrives/unidades vazias e partições minúsculas (recuperação etc.)
    disks
        .list()
        .iter()
        .filter(|d| d.total_space() >= 2 * 1024u64.pow(3))
}

/// Discos (para o sysinfo).
pub fn discos() -> Value {
    let disks = Disks::new_with_refreshed_list();
    let lista: Vec<Value> = discos_validos(&disks)
        .map(|d| {
            let tipo = match d.kind() {
                DiskKind::SSD => "SSD",
                DiskKind::HDD => "HDD",
                _ => "",
            };
            json!({
                "nome": d.mount_point().to_string_lossy().trim_end_matches(['\\', '/']).to_string(),
                "total_gb": gb(d.total_space()),
                "livre_gb": gb(d.available_space()),
                "tipo": tipo,
                "sistema_arquivos": d.file_system().to_string_lossy(),
            })
        })
        .collect();
    Value::Array(lista)
}

/// Campos extras do sysinfo: código do cliente, discos e placas de rede.
/// Pode demorar alguns segundos (no Windows consulta o WMI): chamar fora do
/// laço assíncrono (spawn_blocking).
pub fn extras_sysinfo() -> Value {
    let mut v = json!({ "discos": discos() });
    let codigo = cliente();
    if !codigo.is_empty() {
        v["cliente"] = json!(codigo);
    }
    #[cfg(windows)]
    if let Some(rede) = windows::placas_de_rede() {
        v["rede"] = rede;
    }
    #[cfg(windows)]
    if let Some(programas) = windows::programas_instalados() {
        v["programas"] = programas;
    }
    if let Some(ip) = ip_publico_v4() {
        v["ip_publico"] = json!(ip);
    }
    v
}

/// Serviço que responde só por IPv4 com o IP público de quem pergunta.
const URL_IP_V4: &str = "https://api.ipify.org";

/// IPv4 público da internet da máquina. O site só enxerga o IPv6 quando a
/// conexão sai por IPv6 (o Windows prefere IPv6 quando a internet tem), e é o
/// IPv4 que o cliente conhece e que identifica a marca do provedor.
/// Chamado no sysinfo (de hora em hora), fora da tarefa assíncrona.
pub fn ip_publico_v4() -> Option<String> {
    let resp = crate::hbbs_http::create_http_client_with_url(URL_IP_V4)
        .get(URL_IP_V4)
        .timeout(std::time::Duration::from_secs(8))
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    ipv4_publico(&resp.text().ok()?)
}

/// Aceita só um IPv4 público (atrás de proxy ou portal de rede o serviço pode
/// responder outra coisa).
fn ipv4_publico(texto: &str) -> Option<String> {
    let ip: std::net::Ipv4Addr = texto.trim().parse().ok()?;
    let [a, b, ..] = ip.octets();
    let cgnat = a == 100 && (64..=127).contains(&b);
    if ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || cgnat
    {
        return None;
    }
    Some(ip.to_string())
}

// ---------------------------------------------------------------------------
// Comandos do painel
// ---------------------------------------------------------------------------

/// Argumento do executável que mostra a mensagem do painel na tela do usuário
/// (processo à parte, aberto na sessão de quem está logado).
pub const ARG_AVISO: &str = "--suportemv-aviso";

struct Comando {
    id: String,
    tipo: String,
    args: Value,
}

impl Comando {
    fn de(v: &Value) -> Option<Self> {
        Some(Self {
            id: v.get("id")?.as_str()?.to_owned(),
            tipo: v.get("tipo")?.as_str()?.to_owned(),
            args: v.get("args").cloned().unwrap_or(Value::Null),
        })
    }
}

/// Recebe o campo `suportemv` da resposta do heartbeat e executa cada comando
/// numa thread própria (podem demorar: download, limpeza). Cada um manda o
/// resultado para `/api/comando` quando termina.
pub fn executar_comandos(lista: Value) {
    let Value::Array(itens) = lista else {
        hbb_common::log::warn!("SuporteMV: comandos em formato inesperado");
        return;
    };
    for c in itens.iter().filter_map(Comando::de) {
        std::thread::spawn(move || {
            hbb_common::log::info!("SuporteMV: comando {} ({})", c.tipo, c.id);
            let (ok, saida) = executar(&c);
            hbb_common::log::info!("SuporteMV: comando {} terminou: ok={ok} {saida}", c.id);
            responder(&Config::get_id(), &c.id, ok, &saida, false);
        });
    }
}

fn executar(c: &Comando) -> (bool, String) {
    let texto = |campo: &str| c.args.get(campo).and_then(|v| v.as_str()).unwrap_or_default().to_owned();
    #[cfg(windows)]
    {
        match c.tipo.as_str() {
            "reiniciar" => windows::reiniciar(),
            "limpar_temp" => windows::limpar_temporarios(),
            "mensagem" => windows::abrir_aviso(&c.id, &texto("titulo"), &texto("texto")),
            "arquivo" => windows::receber_arquivo(
                &texto("url"),
                &texto("nome"),
                &texto("destino"),
                c.args.get("tamanho").and_then(|v| v.as_u64()).unwrap_or(0),
            ),
            outro => (false, format!("Comando \"{outro}\" não é suportado por esta versão do SuporteMV.")),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = texto;
        (false, format!("O comando \"{}\" só funciona no Windows por enquanto.", c.tipo))
    }
}

/// Opção ligada ("Y") quando o cliente tem o contador de impressões ativo no
/// painel. Vem na resposta do heartbeat (`"impressao": true|false`).
pub const OPTION_IMPRESSAO: &str = "suportemv-impressao";
/// Último `EventRecordID` do log de impressão já enviado. Vazio = ainda não
/// marcou a posição (a primeira leitura só marca, não manda o passado).
pub const OPTION_IMPRESSAO_ULTIMO: &str = "suportemv-impressao-ultimo";
/// Intervalo entre as leituras do log de impressão.
#[cfg(windows)]
const INTERVALO_IMPRESSAO: std::time::Duration = std::time::Duration::from_secs(5 * 60);
/// Trabalhos por leitura (o site aceita até 500 por envio).
#[cfg(windows)]
const LOTE_IMPRESSAO: usize = 500;

#[cfg(windows)]
static COLETOR_IMPRESSAO: std::sync::Once = std::sync::Once::new();

fn impressao_ligada() -> bool {
    Config::get_option(OPTION_IMPRESSAO) == "Y"
}

/// Chamado a cada heartbeat com o valor de `impressao` que o painel mandou.
/// Ao ligar, a contagem começa daquele momento (impressões de antes não contam).
pub fn definir_impressao(ativo: bool) {
    if ativo != impressao_ligada() {
        hbb_common::log::info!("SuporteMV: contador de impressões {}", if ativo { "ligado" } else { "desligado" });
        Config::set_option(OPTION_IMPRESSAO.to_owned(), if ativo { "Y" } else { "" }.to_owned());
        if ativo {
            Config::set_option(OPTION_IMPRESSAO_ULTIMO.to_owned(), String::new());
        }
    }
    #[cfg(windows)]
    if ativo {
        COLETOR_IMPRESSAO.call_once(|| {
            std::thread::spawn(coletar_impressoes);
        });
    }
}

/// Fica de olho no log de impressão enquanto o contador estiver ligado.
#[cfg(windows)]
fn coletar_impressoes() {
    windows::ligar_log_impressao();
    loop {
        if impressao_ligada() {
            // lê em lotes até esvaziar (ou até falhar o envio)
            for _ in 0..20 {
                if !coletar_lote() {
                    break;
                }
            }
        }
        std::thread::sleep(INTERVALO_IMPRESSAO);
    }
}

/// Lê um lote do log e manda. Devolve `true` se o lote veio cheio e foi
/// enviado (vale ler de novo na hora).
#[cfg(windows)]
fn coletar_lote() -> bool {
    let ultimo = Config::get_option(OPTION_IMPRESSAO_ULTIMO).trim().parse::<i64>().ok();
    let Some(lido) = windows::ler_log_impressao(ultimo.unwrap_or(-1), LOTE_IMPRESSAO) else {
        return false;
    };
    let Some(proximo) = lido.get("proximo").and_then(|v| v.as_i64()) else {
        return false;
    };
    let guardar = |n: i64| Config::set_option(OPTION_IMPRESSAO_ULTIMO.to_owned(), n.to_string());
    if ultimo.is_none() {
        // primeira vez: só marca onde o log está
        guardar(proximo);
        return false;
    }
    let lidos = lido.get("lidos").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let usb = trabalhos_usb(lido.get("trabalhos").unwrap_or(&Value::Null));
    if !usb.is_empty() {
        match enviar_impressoes(usb) {
            Some(desativado) => {
                if desativado {
                    definir_impressao(false);
                }
            }
            None => return false, // tenta de novo na próxima volta, da mesma posição
        }
    }
    guardar(proximo);
    lidos >= LOTE_IMPRESSAO
}

/// Fica só com o que saiu por porta USB (`USB001`, `DOT4_001`...) e no formato
/// do painel. Impressora de rede, PDF e afins não entram.
#[cfg_attr(not(windows), allow(dead_code))]
fn trabalhos_usb(trabalhos: &Value) -> Vec<Value> {
    let Value::Array(itens) = trabalhos else {
        return Vec::new();
    };
    itens
        .iter()
        .filter_map(|t| {
            let porta = t.get("porta")?.as_str()?.trim();
            let p = porta.to_ascii_uppercase();
            if !(p.starts_with("USB") || p.starts_with("DOT4")) {
                return None;
            }
            let impressora = t.get("impressora")?.as_str()?.trim();
            if impressora.is_empty() {
                return None;
            }
            let usuario = t.get("usuario").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
            Some(json!({
                "registro": t.get("registro")?.as_i64().filter(|n| *n > 0)?,
                "quando": t.get("quando")?.as_str()?,
                "impressora": impressora.chars().take(200).collect::<String>(),
                "porta": porta.chars().take(60).collect::<String>(),
                "paginas": t.get("paginas").and_then(|v| v.as_i64()).unwrap_or(0).clamp(0, 100_000),
                "usuario": usuario.map(|u| u.chars().take(120).collect::<String>()),
            }))
        })
        .collect()
}

/// Manda as impressões ao painel. `Some(desativado)` se o painel aceitou;
/// `None` se não deu para mandar.
#[cfg(windows)]
fn enviar_impressoes(trabalhos: Vec<Value>) -> Option<bool> {
    let url = format!("{}/api/impressoes", api_server());
    let corpo = json!({ "id": Config::get_id(), "uuid": uuid_maquina(), "trabalhos": trabalhos }).to_string();
    let resp = crate::hbbs_http::create_http_client_with_url(&url)
        .post(&url)
        .header("Content-Type", "application/json")
        .body(corpo)
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .ok()?;
    if !resp.status().is_success() {
        hbb_common::log::warn!("SuporteMV: envio de impressões respondeu {}", resp.status());
        return None;
    }
    let v: Value = serde_json::from_str(&resp.text().ok()?).ok()?;
    if v.get("ok").and_then(|o| o.as_bool()) != Some(true) {
        hbb_common::log::warn!("SuporteMV: painel recusou as impressões");
        return None;
    }
    Some(v.get("desativado").and_then(|d| d.as_bool()).unwrap_or(false))
}

fn uuid_maquina() -> String {
    use hbb_common::base64::{engine::general_purpose::STANDARD, Engine as _};
    STANDARD.encode(hbb_common::get_uuid())
}

/// Manda o resultado de um comando ao painel. `confirmacao` = o usuário fechou
/// a mensagem na tela (o servidor anota o horário).
fn responder(id_maquina: &str, comando: &str, ok: bool, saida: &str, confirmacao: bool) {
    let url = format!("{}/api/comando", api_server());
    let corpo = json!({
        "id": id_maquina,
        "uuid": uuid_maquina(),
        "comando": comando,
        "ok": ok,
        "saida": saida,
        "confirmacao": confirmacao,
    })
    .to_string();
    for tentativa in 0..3 {
        let resp = crate::hbbs_http::create_http_client_with_url(&url)
            .post(&url)
            .header("Content-Type", "application/json")
            .body(corpo.clone())
            .timeout(std::time::Duration::from_secs(20))
            .send();
        match resp {
            Ok(r) if r.status().is_success() => return,
            _ => std::thread::sleep(std::time::Duration::from_secs(5 * (tentativa + 1))),
        }
    }
    hbb_common::log::warn!("SuporteMV: não consegui mandar o resultado do comando {comando}");
}

/// Processo aberto com `--suportemv-aviso <comando> <id da máquina> <texto>`:
/// mostra a mensagem por cima de tudo e, quando o usuário clica em OK, avisa o
/// painel.
#[cfg(windows)]
pub fn mostrar_aviso(args: &[String]) {
    let (Some(comando), Some(id_maquina), Some(codificado)) = (args.first(), args.get(1), args.get(2)) else {
        return;
    };
    let Some((titulo, texto)) = decodificar_aviso(codificado) else {
        return;
    };
    windows::caixa_de_mensagem(&titulo, &texto);
    responder(id_maquina, comando, true, "", true);
}

/// Título e texto vão juntos num só argumento, em base64 sem caracteres que
/// precisem de aspas na linha de comando.
fn codificar_aviso(titulo: &str, texto: &str) -> String {
    use hbb_common::base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    URL_SAFE_NO_PAD.encode(json!({ "titulo": titulo, "texto": texto }).to_string())
}

fn decodificar_aviso(s: &str) -> Option<(String, String)> {
    use hbb_common::base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    let v: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(s.trim()).ok()?).ok()?;
    let texto = v.get("texto")?.as_str()?.trim().to_owned();
    if texto.is_empty() {
        return None;
    }
    let titulo = v
        .get("titulo")
        .and_then(|t| t.as_str())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or("Suporte MavenHub")
        .to_owned();
    Some((titulo, texto))
}

/// Nome seguro para gravar no Windows: sem pasta, sem caracteres proibidos,
/// sem nome reservado (CON, NUL...).
fn nome_de_arquivo_seguro(nome: &str) -> String {
    let base = nome.rsplit(['/', '\\']).next().unwrap_or(nome);
    let limpo: String = base
        .chars()
        .map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .collect();
    let limpo = limpo.trim().trim_end_matches(['.', ' ']).to_owned();
    let raiz = limpo.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reservado = ["CON", "PRN", "AUX", "NUL"].contains(&raiz.as_str())
        || ((raiz.starts_with("COM") || raiz.starts_with("LPT"))
            && raiz.len() == 4
            && raiz.as_bytes()[3].is_ascii_digit());
    if limpo.is_empty() || reservado {
        format!("arquivo_{limpo}")
    } else {
        limpo.chars().take(200).collect()
    }
}

/// `nome.ext` -> `nome (2).ext`, `nome (3).ext`... até achar um livre.
fn caminho_livre(pasta: &std::path::Path, nome: &str) -> std::path::PathBuf {
    let p = pasta.join(nome);
    if !p.exists() {
        return p;
    }
    let (raiz, ext) = match nome.rfind('.') {
        Some(i) if i > 0 => (&nome[..i], &nome[i..]),
        _ => (nome, ""),
    };
    (2..)
        .map(|n| pasta.join(format!("{raiz} ({n}){ext}")))
        .find(|p| !p.exists())
        .unwrap()
}

/// 1536 -> "1,5 KB"
fn tamanho_legivel(bytes: u64) -> String {
    let unidades = ["bytes", "KB", "MB", "GB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < unidades.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} bytes")
    } else {
        format!("{:.1} {}", v, unidades[i]).replace('.', ",")
    }
}

/// Leitura de desempenho mandada no heartbeat. Guarda o `System` entre as
/// chamadas para o uso de CPU ser a média desde a leitura anterior.
pub struct Saude {
    sys: System,
}

impl Saude {
    pub fn new() -> Self {
        let mut sys = System::new();
        sys.refresh_cpu_usage();
        Self { sys }
    }

    pub fn leitura(&mut self) -> Value {
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        let cpu = self.sys.global_cpu_info().cpu_usage() as f64;
        let total = self.sys.total_memory();
        let ram = if total > 0 {
            (total.saturating_sub(self.sys.available_memory())) as f64 / total as f64 * 100.0
        } else {
            0.0
        };
        let disks = Disks::new_with_refreshed_list();
        let disco_livre_min = discos_validos(&disks)
            .map(|d| d.available_space() as f64 / d.total_space() as f64 * 100.0)
            .fold(None, |acc: Option<f64>, x| Some(acc.map_or(x, |a| a.min(x))));
        let mut v = json!({
            "cpu": pct(cpu),
            "ram": pct(ram),
            "uptime_s": self.sys.uptime(),
        });
        if let Some(d) = disco_livre_min {
            v["disco_livre_min"] = json!(pct(d));
        }
        v
    }
}

#[cfg(windows)]
mod windows {
    use hbb_common::{
        base64::{engine::general_purpose::STANDARD, Engine as _},
        log,
    };
    use serde_json::Value;
    use std::{
        io::Read,
        os::windows::{fs::MetadataExt, process::CommandExt},
        path::{Path, PathBuf},
        process::{Command, Stdio},
        time::{Duration, Instant, SystemTime},
    };

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const TEMPO_MAXIMO: Duration = Duration::from_secs(20);

    // Placas com conexão de rede (Win32_NetworkAdapter.NetConnectionID) e a
    // configuração IP de cada uma. Sai um array JSON no formato do painel.
    const SCRIPT_REDE: &str = r#"
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$ErrorActionPreference = 'SilentlyContinue'
$ProgressPreference = 'SilentlyContinue'
$cfg = @{}
Get-CimInstance Win32_NetworkAdapterConfiguration | ForEach-Object { $cfg[[int]$_.Index] = $_ }
$r = @(Get-CimInstance Win32_NetworkAdapter | Where-Object { $_.NetConnectionID } | ForEach-Object {
  $c = $cfg[[int]$_.Index]
  $ips = @(); $i = 0
  foreach ($ip in @($c.IPAddress)) {
    if ($ip -match '^\d+\.\d+\.\d+\.\d+$') {
      $m = @($c.IPSubnet)[$i]
      if ($m -match '\.') {
        $p = 0
        foreach ($o in $m.Split('.')) { $p += ([Convert]::ToString([int]$o, 2) -replace '0', '').Length }
        $ips += "$ip/$p"
      } else { $ips += $ip }
    }
    $i++
  }
  $txt = $_.Name + ' ' + $_.NetConnectionID
  $wifi = $txt -match 'Wi-?Fi|Wireless|WLAN|802\.11'
  $virt = (-not $_.PhysicalAdapter) -or ($txt -match 'Hyper-V|vEthernet|VMware|VirtualBox|Virtual|TAP-|WAN Miniport|Loopback|Bluetooth')
  [ordered]@{
    nome = $_.NetConnectionID
    descricao = $_.Name
    tipo = $(if ($wifi) { 'Wi-Fi' } else { 'Cabo (Ethernet)' })
    conectada = ($_.NetConnectionStatus -eq 2)
    virtual = [bool]$virt
    ipv4 = $ips
    dhcp = [bool]$c.DHCPEnabled
    servidor_dhcp = $(if ($c.DHCPServer) { $c.DHCPServer } else { $null })
    gateway = @($c.DefaultIPGateway | Where-Object { $_ -match '\.' })
    dns = @($c.DNSServerSearchOrder | Where-Object { $_ })
    mac = $(if ($_.MACAddress) { $_.MACAddress -replace ':', '-' } else { $null })
    velocidade_mbps = $(if ($_.Speed -and $_.Speed -lt 1e12) { [int]($_.Speed / 1e6) } else { $null })
  }
})
ConvertTo-Json -InputObject $r -Depth 4 -Compress
"#;

    fn powershell() -> String {
        let raiz = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
        format!("{raiz}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe")
    }

    /// Roda um script do PowerShell escondido, com tempo máximo.
    fn rodar(script: &str) -> Option<String> {
        let utf16: Vec<u8> = script.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let mut filho = Command::new(powershell())
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-EncodedCommand",
                &STANDARD.encode(utf16),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .ok()?;
        let mut saida = filho.stdout.take()?;
        let leitor = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = saida.read_to_string(&mut s);
            s
        });
        let inicio = Instant::now();
        loop {
            match filho.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if inicio.elapsed() < TEMPO_MAXIMO => {
                    std::thread::sleep(Duration::from_millis(100))
                }
                _ => {
                    log::warn!("SuporteMV: PowerShell passou do tempo, encerrando");
                    let _ = filho.kill();
                    let _ = filho.wait();
                    return None;
                }
            }
        }
        leitor.join().ok()
    }

    pub fn placas_de_rede() -> Option<Value> {
        let saida = rodar(SCRIPT_REDE)?;
        match serde_json::from_str::<Value>(saida.trim().trim_start_matches('\u{feff}')) {
            Ok(v @ Value::Array(_)) => Some(v),
            Ok(_) => None,
            Err(e) => {
                log::warn!("SuporteMV: rede em formato inesperado: {e}");
                None
            }
        }
    }

    // Programas da lista "Adicionar/remover programas": HKLM (64 e 32 bits) e
    // os instalados só para um usuário (HKEY_USERS de quem tem perfil carregado).
    // Sem componentes do sistema e sem atualizações do Windows.
    const SCRIPT_PROGRAMAS: &str = r#"
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$ErrorActionPreference = 'SilentlyContinue'
$ProgressPreference = 'SilentlyContinue'
$chaves = @(
  'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*',
  'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*'
)
Get-ChildItem Registry::HKEY_USERS | Where-Object { $_.PSChildName -match '^S-1-5-21-[\d-]+$' } | ForEach-Object {
  $chaves += "Registry::HKEY_USERS\$($_.PSChildName)\Software\Microsoft\Windows\CurrentVersion\Uninstall\*"
}
$vistos = @{}
$r = @(foreach ($k in $chaves) {
  Get-ItemProperty $k | Where-Object {
    $_.DisplayName -and $_.SystemComponent -ne 1 -and -not $_.ParentKeyName -and $_.ReleaseType -notmatch 'Update|Hotfix'
  } | ForEach-Object {
    $nome = ([string]$_.DisplayName).Trim()
    $versao = $(if ($_.DisplayVersion) { ([string]$_.DisplayVersion).Trim() } else { $null })
    $chave = "$nome|$versao"
    if (-not $vistos.ContainsKey($chave)) {
      $vistos[$chave] = 1
      $data = $null
      if ([string]$_.InstallDate -match '^(\d{4})(\d{2})(\d{2})$') { $data = "$($Matches[1])-$($Matches[2])-$($Matches[3])" }
      $tam = $null
      if (($_.EstimatedSize -as [double]) -gt 0) { $tam = [math]::Round(($_.EstimatedSize -as [double]) / 1024, 1) }
      [ordered]@{
        nome = $nome
        versao = $versao
        editor = $(if ($_.Publisher) { ([string]$_.Publisher).Trim() } else { $null })
        instalado_em = $data
        tamanho_mb = $tam
      }
    }
  }
})
$r = @($r | Sort-Object { $_.nome })
ConvertTo-Json -InputObject $r -Depth 3 -Compress
"#;

    pub fn programas_instalados() -> Option<Value> {
        let saida = rodar(SCRIPT_PROGRAMAS)?;
        match serde_json::from_str::<Value>(saida.trim().trim_start_matches('\u{feff}')) {
            Ok(v @ Value::Array(_)) => Some(v),
            Ok(_) => None,
            Err(e) => {
                log::warn!("SuporteMV: programas em formato inesperado: {e}");
                None
            }
        }
    }

    fn system32(exe: &str) -> String {
        let raiz = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
        format!("{raiz}\\System32\\{exe}")
    }

    const LOG_IMPRESSAO: &str = "Microsoft-Windows-PrintService/Operational";

    /// O log de impressão vem desligado no Windows: liga (precisa de admin; o
    /// serviço do SuporteMV roda como SYSTEM).
    pub fn ligar_log_impressao() {
        let st = Command::new(system32("wevtutil.exe"))
            .args(["sl", LOG_IMPRESSAO, "/e:true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        if !matches!(st, Ok(s) if s.success()) {
            log::warn!("SuporteMV: não consegui ligar o log de impressão: {st:?}");
        }
    }

    // Evento 307 = "documento impresso": o spooler só grava quando o trabalho
    // termina bem (cancelado ou com erro não gera 307). Propriedades:
    // [0] trabalho, [1] documento (não lemos), [2] usuário, [3] computador,
    // [4] impressora, [5] porta, [6] bytes, [7] páginas.
    // __ULTIMO__ < 0: só devolve onde o log está (primeira leitura).
    // Log limpo (maior registro < último): volta a ler do começo.
    const SCRIPT_IMPRESSOES: &str = r#"
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$ErrorActionPreference = 'SilentlyContinue'
$ProgressPreference = 'SilentlyContinue'
$log = 'Microsoft-Windows-PrintService/Operational'
$ultimo = [long]__ULTIMO__
$lote = [int]__LOTE__
$inv = [Globalization.CultureInfo]::InvariantCulture
$recente = Get-WinEvent -LogName $log -MaxEvents 1
$maior = $(if ($recente) { [long]$recente.RecordId } else { [long]0 })
if ($ultimo -lt 0) {
  ConvertTo-Json -Compress -InputObject ([ordered]@{ proximo = $maior; lidos = 0; trabalhos = @() })
  exit
}
if ($maior -lt $ultimo) { $ultimo = 0 }
$ev = @(Get-WinEvent -LogName $log -FilterXPath "*[System[(EventID=307) and (EventRecordID>$ultimo)]]" -Oldest -MaxEvents $lote)
$t = @(foreach ($e in $ev) {
  $p = $e.Properties
  [ordered]@{
    registro = [long]$e.RecordId
    quando = $e.TimeCreated.ToUniversalTime().ToString("yyyy-MM-dd'T'HH:mm:ss'Z'", $inv)
    usuario = [string]$p[2].Value
    impressora = [string]$p[4].Value
    porta = [string]$p[5].Value
    paginas = [long]$p[7].Value
  }
})
$proximo = $maior
if ($ev.Count -gt 0) {
  $fim = [long]$ev[-1].RecordId
  if ($ev.Count -ge $lote -or $fim -gt $proximo) { $proximo = $fim }
}
ConvertTo-Json -Compress -Depth 3 -InputObject ([ordered]@{ proximo = $proximo; lidos = $ev.Count; trabalhos = $t })
"#;

    /// Lê os trabalhos impressos depois do registro `ultimo` (até `lote`).
    /// Devolve `{proximo, lidos, trabalhos}`; `proximo` é a nova posição.
    pub fn ler_log_impressao(ultimo: i64, lote: usize) -> Option<Value> {
        let script = SCRIPT_IMPRESSOES
            .replace("__ULTIMO__", &ultimo.to_string())
            .replace("__LOTE__", &lote.to_string());
        let saida = rodar(&script)?;
        match serde_json::from_str::<Value>(saida.trim().trim_start_matches('\u{feff}')) {
            Ok(v @ Value::Object(_)) => Some(v),
            Ok(_) => None,
            Err(e) => {
                log::warn!("SuporteMV: log de impressão em formato inesperado: {e}");
                None
            }
        }
    }

    /// Reinicia em 60 s com o aviso do próprio Windows na tela.
    pub fn reiniciar() -> (bool, String) {
        let st = Command::new(system32("shutdown.exe"))
            .args([
                "/r",
                "/t",
                "60",
                "/d",
                "p:4:1",
                "/c",
                "O suporte MavenHub vai reiniciar este computador em 1 minuto. Salve o que estiver aberto.",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        match st {
            Ok(s) if s.success() => (true, "Reinício agendado: o computador reinicia em 60 segundos.".to_owned()),
            Ok(s) => (false, format!("O Windows recusou o reinício (código {:?}). Pode já haver um desligamento agendado.", s.code())),
            Err(e) => (false, format!("Não consegui chamar o shutdown.exe: {e}")),
        }
    }

    // ---- limpeza de temporários ----

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    /// Só apaga o que não foi mexido nas últimas 24 h (instaladores e
    /// programas abertos costumam usar o Temp no momento).
    const IDADE_MINIMA: Duration = Duration::from_secs(24 * 3600);

    #[derive(Default)]
    struct Limpeza {
        bytes: u64,
        arquivos: u64,
        em_uso: u64,
    }

    fn pastas_temporarias() -> Vec<PathBuf> {
        let mut pastas = Vec::new();
        let raiz = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
        pastas.push(PathBuf::from(format!("{raiz}\\Temp")));
        let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_owned());
        if let Ok(perfis) = std::fs::read_dir(format!("{drive}\\Users")) {
            for p in perfis.flatten() {
                let temp = p.path().join("AppData").join("Local").join("Temp");
                if temp.is_dir() {
                    pastas.push(temp);
                }
            }
        }
        pastas
    }

    fn limpar_pasta(pasta: &Path, limite: SystemTime, l: &mut Limpeza) {
        let Ok(itens) = std::fs::read_dir(pasta) else { return };
        for item in itens.flatten() {
            let caminho = item.path();
            let Ok(meta) = std::fs::symlink_metadata(&caminho) else { continue };
            // nunca segue atalho de pasta (junction/symlink) para fora do Temp
            if meta.file_type().is_symlink() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                continue;
            }
            if meta.is_dir() {
                limpar_pasta(&caminho, limite, l);
                let _ = std::fs::remove_dir(&caminho); // só sai se ficou vazia
            } else if meta.modified().map(|m| m < limite).unwrap_or(false) {
                match std::fs::remove_file(&caminho) {
                    Ok(_) => {
                        l.bytes += meta.len();
                        l.arquivos += 1;
                    }
                    Err(_) => l.em_uso += 1,
                }
            }
        }
    }

    pub fn limpar_temporarios() -> (bool, String) {
        let limite = SystemTime::now() - IDADE_MINIMA;
        let mut l = Limpeza::default();
        let pastas = pastas_temporarias();
        for p in &pastas {
            limpar_pasta(p, limite, &mut l);
        }
        let mut msg = format!(
            "Liberados {} ({} arquivos) em {} pastas temporárias.",
            super::tamanho_legivel(l.bytes),
            l.arquivos,
            pastas.len()
        );
        if l.em_uso > 0 {
            msg += &format!(" {} arquivos em uso ficaram.", l.em_uso);
        }
        (true, msg)
    }

    // ---- mensagem na tela ----

    /// Abre o próprio executável com `--suportemv-aviso` na sessão de quem está
    /// logado (o serviço roda em outra sessão e não aparece na tela).
    pub fn abrir_aviso(comando: &str, titulo: &str, texto: &str) -> (bool, String) {
        if texto.trim().is_empty() {
            return (false, "Mensagem vazia.".to_owned());
        }
        let codificado = super::codificar_aviso(titulo, texto);
        let id = hbb_common::config::Config::get_id();
        match crate::platform::windows::run_as_user(vec![super::ARG_AVISO, comando, id.as_str(), codificado.as_str()]) {
            Ok(_) => (true, "Mensagem exibida na tela.".to_owned()),
            Err(e) => (false, format!("Não consegui abrir a mensagem na tela (ninguém logado?): {e}")),
        }
    }

    pub fn caixa_de_mensagem(titulo: &str, texto: &str) {
        use winapi::um::winuser::{
            MessageBoxW, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MB_SYSTEMMODAL, MB_TOPMOST,
        };
        let largo = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let (t, m) = (largo(titulo), largo(texto));
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                m.as_ptr(),
                t.as_ptr(),
                MB_OK | MB_ICONINFORMATION | MB_TOPMOST | MB_SETFOREGROUND | MB_SYSTEMMODAL,
            );
        }
    }

    // ---- receber arquivo ----

    fn pasta_destino(destino: &str) -> PathBuf {
        let publico = std::env::var("PUBLIC").unwrap_or_else(|_| {
            let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_owned());
            format!("{drive}\\Users\\Public")
        });
        match destino {
            "area_de_trabalho" => PathBuf::from(publico).join("Desktop"),
            _ => PathBuf::from(publico).join("Downloads").join("SuporteMV"),
        }
    }

    /// Baixa o arquivo do link assinado do painel e grava na Área de trabalho
    /// pública ou em Downloads\SuporteMV. Só grava: nunca executa.
    pub fn receber_arquivo(url: &str, nome: &str, destino: &str, tamanho: u64) -> (bool, String) {
        if !url.starts_with("https://") {
            return (false, "Link do arquivo inválido ou expirado.".to_owned());
        }
        let pasta = pasta_destino(destino);
        if let Err(e) = std::fs::create_dir_all(&pasta) {
            return (false, format!("Não consegui criar {}: {e}", pasta.display()));
        }
        let final_ = super::caminho_livre(&pasta, &super::nome_de_arquivo_seguro(nome));
        // baixa com outro nome e só renomeia quando chegou inteiro
        let mut parcial = final_.clone().into_os_string();
        parcial.push(".suportemv-parcial");
        let parcial = PathBuf::from(parcial);
        let resultado = (|| -> Result<u64, String> {
            let resp = crate::hbbs_http::create_http_client_with_url(url)
                .get(url)
                .timeout(Duration::from_secs(15 * 60))
                .send()
                .map_err(|e| format!("download falhou: {e}"))?;
            if !resp.status().is_success() {
                return Err(format!("download recusado ({}): o link pode ter expirado", resp.status()));
            }
            let mut arq = std::fs::File::create(&parcial).map_err(|e| format!("não consegui gravar: {e}"))?;
            // nunca grava mais que o tamanho anunciado (+1 MB de folga)
            let mut limitado = resp.take(tamanho + 1024 * 1024);
            let copiado = std::io::copy(&mut limitado, &mut arq).map_err(|e| format!("download interrompido: {e}"))?;
            if tamanho > 0 && copiado != tamanho {
                return Err(format!("tamanho diferente do enviado ({copiado} de {tamanho} bytes)"));
            }
            Ok(copiado)
        })();
        match resultado.and_then(|n| std::fs::rename(&parcial, &final_).map(|_| n).map_err(|e| e.to_string())) {
            Ok(n) => (true, format!("Salvo em {} ({}).", final_.display(), super::tamanho_legivel(n))),
            Err(e) => {
                let _ = std::fs::remove_file(&parcial);
                (false, format!("Arquivo não recebido: {e}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        codificar_aviso, decodificar_aviso, ipv4_publico, nome_de_arquivo_seguro, parse_cliente,
        tamanho_legivel, trabalhos_usb,
    };
    use serde_json::json;

    #[test]
    fn so_conta_impressora_usb() {
        let lidos = json!([
            { "registro": 10, "quando": "2026-12-08T14:03:11Z", "impressora": "HP LaserJet M1132", "porta": "USB001", "paginas": 3, "usuario": "maria" },
            { "registro": 11, "quando": "2026-12-08T14:05:00Z", "impressora": "Brother Rede", "porta": "192.168.0.50", "paginas": 5, "usuario": "joao" },
            { "registro": 12, "quando": "2026-12-08T14:06:00Z", "impressora": "Microsoft Print to PDF", "porta": "PORTPROMPT:", "paginas": 2, "usuario": "joao" },
            { "registro": 13, "quando": "2026-12-08T14:07:00Z", "impressora": " Epson L3150 ", "porta": "dot4_001", "paginas": 12, "usuario": "" },
            { "registro": 0, "quando": "2026-12-08T14:08:00Z", "impressora": "HP", "porta": "USB002", "paginas": 1 },
            { "registro": 14, "quando": "2026-12-08T14:09:00Z", "impressora": "", "porta": "USB002", "paginas": 1 },
            { "registro": 15, "quando": "2026-12-08T14:10:00Z", "impressora": "HP", "porta": "USB003", "paginas": -4, "usuario": "ana" }
        ]);
        let usb = trabalhos_usb(&lidos);
        assert_eq!(usb.len(), 3);
        assert_eq!(usb[0], json!({ "registro": 10, "quando": "2026-12-08T14:03:11Z", "impressora": "HP LaserJet M1132", "porta": "USB001", "paginas": 3, "usuario": "maria" }));
        assert_eq!(usb[1]["impressora"], "Epson L3150");
        assert_eq!(usb[1]["usuario"], serde_json::Value::Null);
        assert_eq!(usb[2]["paginas"], 0);
        assert!(trabalhos_usb(&json!(null)).is_empty());
    }

    #[test]
    fn aviso_vai_e_volta_pela_linha_de_comando() {
        let c = codificar_aviso("", "Olá! Vamos reiniciar às 18h \"agora\" & já.\nObrigado");
        assert!(c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'));
        let (t, m) = decodificar_aviso(&c).unwrap();
        assert_eq!(t, "Suporte MavenHub");
        assert_eq!(m, "Olá! Vamos reiniciar às 18h \"agora\" & já.\nObrigado");
        assert_eq!(decodificar_aviso(&codificar_aviso("Aviso", "  ")), None);
        assert_eq!(decodificar_aviso("lixo!!"), None);
        assert_eq!(decodificar_aviso(&codificar_aviso("Aviso", "x")).unwrap().0, "Aviso");
    }

    #[test]
    fn nome_de_arquivo_nao_sai_da_pasta() {
        assert_eq!(nome_de_arquivo_seguro("relatório 2026.pdf"), "relatório 2026.pdf");
        assert_eq!(nome_de_arquivo_seguro("..\\..\\Windows\\win.ini"), "win.ini");
        assert_eq!(nome_de_arquivo_seguro("a/b/c.txt"), "c.txt");
        assert_eq!(nome_de_arquivo_seguro("x:y*z?.txt"), "x_y_z_.txt");
        assert_eq!(nome_de_arquivo_seguro("CON.txt"), "arquivo_CON.txt");
        assert_eq!(nome_de_arquivo_seguro("com1"), "arquivo_com1");
        assert_eq!(nome_de_arquivo_seguro("nota.txt. "), "nota.txt");
        assert_eq!(nome_de_arquivo_seguro(".."), "arquivo_");
    }

    #[test]
    fn tamanho_em_texto() {
        assert_eq!(tamanho_legivel(500), "500 bytes");
        assert_eq!(tamanho_legivel(1536), "1,5 KB");
        assert_eq!(tamanho_legivel(5 * 1024 * 1024), "5,0 MB");
    }

    #[test]
    fn aceita_so_ipv4_publico() {
        assert_eq!(ipv4_publico("186.65.93.117\n").as_deref(), Some("186.65.93.117"));
        assert_eq!(ipv4_publico("8.8.8.8").as_deref(), Some("8.8.8.8"));
        for ruim in [
            "10.0.0.1", "192.168.1.2", "172.16.5.4", "127.0.0.1", "100.64.1.1", "169.254.1.1",
            "0.0.0.0", "2804:6f80::1", "<html>", "",
        ] {
            assert_eq!(ipv4_publico(ruim), None, "{ruim}");
        }
    }

    #[test]
    fn le_codigo_do_nome_do_instalador() {
        assert_eq!(parse_cliente("SuporteMV-cliente-DEMO2345.exe").as_deref(), Some("DEMO2345"));
        assert_eq!(parse_cliente("SuporteMV-cliente-demo2345.exe").as_deref(), Some("DEMO2345"));
        // cópia repetida no Downloads
        assert_eq!(parse_cliente("SuporteMV-cliente-DEMO2345 (1).exe").as_deref(), Some("DEMO2345"));
        assert_eq!(parse_cliente("SuporteMV-cliente-DEMO2345(2).exe").as_deref(), Some("DEMO2345"));
        // caminho completo
        assert_eq!(
            parse_cliente("C:\\Users\\x\\Downloads\\SuporteMV-cliente-AB12CD34.exe").as_deref(),
            Some("AB12CD34")
        );
    }

    #[test]
    fn ignora_nomes_sem_codigo() {
        assert_eq!(parse_cliente("SuporteMV.exe"), None);
        assert_eq!(parse_cliente("SuporteMV-Windows-x64.exe"), None);
        assert_eq!(parse_cliente("SuporteMV-cliente-.exe"), None);
        assert_eq!(parse_cliente("SuporteMV-cliente-AB.exe"), None);
        assert_eq!(parse_cliente("SuporteMV-cliente-ABCDEFGHIJKLMNOPQ.exe"), None);
    }
}
