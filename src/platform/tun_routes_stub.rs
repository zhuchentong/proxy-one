//! TUN 路由管理的非 Linux stub：TUN 数据面仅支持 Linux，此层只保证
//! 业务层可以在任何平台引用同名 API 并得到明确的「不支持」错误。

use super::tun_routes_spec::TunRouteSpec;

pub async fn apply(_spec: &TunRouteSpec) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "TUN 仅支持 Linux",
    ))
}

pub async fn revert(_spec: &TunRouteSpec) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "TUN 仅支持 Linux",
    ))
}

pub fn detect_default() -> Option<(std::net::Ipv4Addr, String)> {
    None
}
