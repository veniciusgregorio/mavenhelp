//! SuporteMV: integração com o painel da equipe (site MavenHub, rota /painel).
//!
//! O painel recebe o sinal de vida (`/api/heartbeat`) e as informações da
//! máquina (`/api/sysinfo`) no próprio site. Este módulo junta o que o RustDesk
//! padrão não manda:
//! - código do cliente, lido do nome do instalador (`SuporteMV-cliente-ABCD2345.exe`);
//! - discos, placas de rede e IPv4 público (no sysinfo);
//! - uso de CPU, RAM e disco (no heartbeat).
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
        os::windows::process::CommandExt,
        process::{Command, Stdio},
        time::{Duration, Instant},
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
}

#[cfg(test)]
mod tests {
    use super::{ipv4_publico, parse_cliente};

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
