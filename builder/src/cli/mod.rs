#[path = "../../../native/cli/arg.rs"]
pub mod arg;

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Debug, Clone, clap::Args)]
pub struct PackArgs {
    #[clap(long, short = 'o', default_value = "output.exe")]
    pub output: PathBuf,
    #[clap(long, short = 'c', default_value = ".config.json")]
    pub config: PathBuf,
    #[clap(long, short = 't')]
    pub image: Option<PathBuf>,
    #[clap(long, short = 'm')]
    pub metadata: Option<PathBuf>,
    #[clap(long, short = 'd')]
    pub data_dir: Option<PathBuf>,
    #[clap(long)]
    pub icon: Option<PathBuf>,
    /// 裸安装器 exe 路径；缺省从自身拼接的 bundle 提取，只有未拼接的裸 builder 才需要显式指定
    #[clap(long, short = 'b')]
    pub base: Option<PathBuf>,
    /// 单个小文件合并窗口的上限（MiB），即 `split` 产出的单个合并 cas 块上限；
    /// 大文件独立成块不拆分。设为部署 CDN 的单文件限制
    #[clap(long, default_value = "480")]
    pub max_window_mib: u64,
}

/// 补丁保留上限：百分比（按压缩后新文件体积比例）或绝对体积。
#[derive(Debug, Clone, PartialEq)]
pub enum DiffLimit {
    Percent(f64),
    Bytes(u64),
}

impl DiffLimit {
    /// 该上限作用于 `target_comp`（压缩后新文件字节数）时允许的最大压缩补丁字节数
    pub fn cap_bytes(&self, target_comp: u64) -> u64 {
        match self {
            // f64 精度足以覆盖 2^53 以内的文件体积，远超实际安装包
            DiffLimit::Percent(pct) => (target_comp as f64 * pct / 100.0).floor() as u64,
            DiffLimit::Bytes(bytes) => *bytes,
        }
    }
}

/// 解析体积字符串：`B` 或无单位为字节，`K`/`KiB`、`M`/`MiB`、`G`/`GiB` 按 1024 进制，
/// `KB`/`MB`/`GB` 按 1000 进制（大小写不敏感），支持小数如 `1.5M`。
pub fn parse_size(input: &str) -> Result<u64, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("size must not be empty".to_string());
    }
    if trimmed.starts_with('-') || trimmed.starts_with('+') {
        return Err(format!("size `{trimmed}` must not carry a sign"));
    }
    let split_at = trimmed
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(trimmed.len());
    let (digits, unit) = trimmed.split_at(split_at);
    if digits.is_empty() {
        return Err(format!("size `{trimmed}` misses a numeric value"));
    }
    let value: f64 = digits
        .parse()
        .map_err(|_| format!("size `{trimmed}` has an invalid numeric part `{digits}`"))?;
    if !value.is_finite() {
        return Err(format!("size `{trimmed}` must be finite"));
    }
    let multiplier: u64 = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kib" => 1024,
        "m" | "mib" => 1024 * 1024,
        "g" | "gib" => 1024 * 1024 * 1024,
        "kb" => 1000,
        "mb" => 1000 * 1000,
        "gb" => 1000 * 1000 * 1000,
        other => return Err(format!("size `{trimmed}` has an unknown unit `{other}`")),
    };
    let bytes = value * multiplier as f64;
    if bytes < 0.0 || bytes > u64::MAX as f64 {
        return Err(format!("size `{trimmed}` is out of range"));
    }
    Ok(bytes.round() as u64)
}

/// 解析 `--diff-max`：`50%`/`40%`/`33.5%` 为百分比（要求 `0 < pct <= 100`），
/// 其余按 [`parse_size`] 的体积语法解析（要求 `> 0`）。
pub fn parse_diff_max(input: &str) -> Result<DiffLimit, String> {
    let trimmed = input.trim();
    if let Some(pct_str) = trimmed.strip_suffix('%') {
        if pct_str.starts_with('-') || pct_str.starts_with('+') {
            return Err(format!("diff-max `{trimmed}` must not carry a sign"));
        }
        let pct: f64 = pct_str
            .parse()
            .map_err(|_| format!("diff-max `{trimmed}` has an invalid percentage"))?;
        if !pct.is_finite() || pct <= 0.0 || pct > 100.0 {
            return Err(format!(
                "diff-max `{trimmed}` percentage must be in (0, 100]"
            ));
        }
        return Ok(DiffLimit::Percent(pct));
    }
    let bytes = parse_size(trimmed).map_err(|e| format!("diff-max {e}"))?;
    if bytes == 0 {
        return Err(format!("diff-max `{trimmed}` must be greater than 0"));
    }
    Ok(DiffLimit::Bytes(bytes))
}

#[derive(Debug, Clone, clap::Args)]
pub struct GenArgs {
    #[clap(long, short = 'i')]
    pub input_dir: PathBuf,
    #[clap(long, short = 'm')]
    pub output_metadata: PathBuf,
    #[clap(long, short = 'o')]
    pub output_dir: PathBuf,
    #[clap(long, short = 'r')]
    pub repo: String,
    #[clap(long, short = 't')]
    pub tag: String,
    /// 旧版本文件的目录，或一个旧安装包；安装包同时提供可复用的压缩帧
    #[clap(long, short = 'd')]
    pub diff_vers: Option<Vec<String>>,
    #[clap(long, short = 'x')]
    pub diff_ignore: Option<Vec<String>>,
    #[clap(long, short = 'u')]
    pub updater: Option<PathBuf>,
    #[clap(long, short = 'p')]
    pub updater_name: Option<String>,
    #[clap(long, short = 'j', default_value = "2")]
    pub zstd_concurrency: usize,
    /// 补丁保留上限（可重复，AND 取最严：补丁必须同时满足全部上限）。
    /// 百分比（如 `50%`、`33.5%`，要求 0<pct<=100）按压缩后新文件体积计；
    /// 绝对体积如 `10M`、`10MiB`、`512K`、`512KiB`、`1048576`、`10MB`、`1.5M`
    /// （大小写不敏感；`B` 或无单位=字节，`K`/`KiB`/`M`/`MiB`/`G`/`GiB` 按 1024 进制，
    /// `KB`/`MB`/`GB` 按 1000 进制）。缺省等价于单个 `50%`；一旦显式传入则不再叠加默认。
    /// 无论参数如何，压缩补丁体积 >= 压缩后新文件体积时一律淘汰。
    #[clap(long, value_parser = parse_diff_max)]
    pub diff_max: Vec<DiffLimit>,
    /// 原始文件体积小于该值时跳过 diff（默认 `1M`；`0` 表示不按大小跳过）。
    /// 体积语法与 `--diff-max` 相同。
    #[clap(long, default_value = "1M", value_parser = parse_size)]
    pub diff_min_size: u64,
}

#[derive(Debug, Clone, clap::Args)]
pub struct AppendArgs {
    #[clap(long, short = 'o', default_value = "output.exe")]
    pub output: PathBuf,
    #[clap(long, short = 'f')]
    pub file: Vec<PathBuf>,
    #[clap(long, short = 'n')]
    pub name: Vec<String>,
}

#[derive(Debug, Clone, clap::Args)]
pub struct ExtractArgs {
    #[clap(long, short = 'i', default_value = "output.exe")]
    pub input: PathBuf,

    // 原有参数保持不变
    #[clap(long, short = 'f')]
    pub file: Vec<PathBuf>,
    #[clap(long, short = 'n')]
    pub name: Vec<String>,

    // 新增参数
    #[clap(long)]
    pub meta_name: Vec<String>,
    #[clap(long)]
    pub all: Option<PathBuf>,
    #[clap(long)]
    pub list: bool,
}

#[derive(Debug, Clone, clap::Args)]
pub struct ReplaceBinArgs {
    /// 输入的安装包文件
    pub input: PathBuf,
    /// 输出的新安装包文件
    #[clap(long, short = 'o')]
    pub output: PathBuf,
    /// 显式指定新 base 程序；缺省取 bundle 末位 PE
    #[clap(long)]
    pub base: Option<PathBuf>,
    /// 写入新 base 的图标；应用名称与窗口标题取自包内配置
    #[clap(long)]
    pub icon: Option<PathBuf>,
}

#[derive(Debug, Clone, clap::Args)]
pub struct SplitArgs {
    /// 输入的最终成品安装包（签名后执行拆包，保证头部字节与完整包源一致）
    #[clap(long, short = 'i')]
    pub input: PathBuf,
    /// 输出目录：写入 cas/{xxh} 块与 <name>.json
    #[clap(long, short = 'o')]
    pub output: PathBuf,
    /// {ver}.json 的文件名（不带扩展名）；缺省取输入文件名
    #[clap(long, short = 'n')]
    pub name: Option<String>,
}

#[derive(Subcommand, Clone, Debug)]
pub enum Command {
    Pack(PackArgs),
    Append(AppendArgs),
    Extract(ExtractArgs),
    Gen(GenArgs),
    ReplaceBin(ReplaceBinArgs),
    Split(SplitArgs),
}

#[derive(Parser)]
#[command(args_conflicts_with_subcommands = true, arg_required_else_help = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[cfg(test)]
mod tests {
    use super::{parse_diff_max, parse_size, DiffLimit};

    #[test]
    fn parse_size_units() {
        assert_eq!(parse_size("1048576").unwrap(), 1048576);
        assert_eq!(parse_size("512K").unwrap(), 512 * 1024);
        assert_eq!(parse_size("512KiB").unwrap(), 512 * 1024);
        assert_eq!(parse_size("10M").unwrap(), 10 * 1024 * 1024);
        assert_eq!(parse_size("10MiB").unwrap(), 10 * 1024 * 1024);
        assert_eq!(parse_size("10MB").unwrap(), 10 * 1000 * 1000);
        assert_eq!(parse_size("1G").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_size("1GiB").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_size("1GB").unwrap(), 1000 * 1000 * 1000);
        assert_eq!(parse_size("100B").unwrap(), 100);
        assert_eq!(parse_size("100").unwrap(), 100);
        // 小数与大小写不敏感
        assert_eq!(parse_size("1.5M").unwrap(), (1.5 * 1024.0 * 1024.0) as u64);
        assert_eq!(parse_size("10mib").unwrap(), 10 * 1024 * 1024);
        assert_eq!(parse_size("0.5K").unwrap(), 512);
        assert_eq!(parse_size("0").unwrap(), 0);
    }

    #[test]
    fn parse_size_rejects_invalid() {
        for bad in ["", "abc", "10X", "-5M", "+5M", "NaN", "inf", "1.2.3M", "M"] {
            assert!(parse_size(bad).is_err(), "expected error for {bad}");
        }
    }

    #[test]
    fn parse_diff_max_percent_and_bytes() {
        assert_eq!(parse_diff_max("50%").unwrap(), DiffLimit::Percent(50.0));
        assert_eq!(parse_diff_max("33.5%").unwrap(), DiffLimit::Percent(33.5));
        assert_eq!(parse_diff_max("100%").unwrap(), DiffLimit::Percent(100.0));
        assert_eq!(parse_diff_max("10M").unwrap(), DiffLimit::Bytes(10 * 1024 * 1024));
        assert_eq!(parse_diff_max("1048576").unwrap(), DiffLimit::Bytes(1048576));
    }

    #[test]
    fn parse_diff_max_rejects_invalid() {
        for bad in ["0%", "0", "0M", "-50%", "+50%", "101%", "150%", "NaN", "inf", "abc", "10X", "%"] {
            assert!(parse_diff_max(bad).is_err(), "expected error for {bad}");
        }
    }
}

