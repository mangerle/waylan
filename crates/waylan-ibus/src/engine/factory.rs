//! IBus 工厂与通用服务接口实现
//!
//! # 设计原理
//! - **实现初衷**：响应 ibus-daemon 的 CreateEngine 请求，为新获取焦点的应用动态分配并注册 Engine 与 Service 对象。
//! - **核心优势**：为每个应用程序分配独立的 D-Bus 对象路径，实现输入状态的上下文隔离与并发安全。
//! - **代价与局限**：依赖宿主 D-Bus 连接的 ObjectServer 动态挂载能力。

use log::{debug, warn};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use zbus::{ObjectServer, OwnedObjectPath, connection::Connection, fdo, interface};

use super::super::keys::IbusSessionCore;
use super::service::IbusEngineService;

/// `org.freedesktop.IBus.Factory` 接口实现
pub struct IbusFactoryService {
    pub(crate) core: Arc<Mutex<IbusSessionCore>>,
    pub(crate) conn_slot: Arc<OnceLock<Connection>>,
    pub(crate) engine_template: IbusEngineService,
    pub(crate) next_engine_id: Arc<AtomicU32>,
}

#[interface(name = "org.freedesktop.IBus.Factory")]
impl IbusFactoryService {
    /// 响应 `ibus-daemon` 的引擎实例创建请求，返回动态创建并注册的微澜引擎对象路径
    async fn create_engine(&self, name: &str) -> fdo::Result<OwnedObjectPath> {
        debug!("[微澜 IBus] 收到 CreateEngine 请求，引擎名: {}", name);

        let (obj_path, path_str) = self.build_engine_object_path()?;
        let conn_registered = match self.conn_slot.get() {
            Some(conn) => {
                self.register_engine_interfaces(conn, &obj_path, &path_str)
                    .await
            }
            None => false,
        };

        if !conn_registered {
            warn!(
                "[微澜 IBus 警告] D-Bus 宿主连接未就绪或接口注册失败，无法为动态路径 {} 注册接口",
                path_str
            );
            return Err(fdo::Error::Failed(
                "D-Bus 宿主连接未就绪或接口注册失败，无法创建引擎实例".to_string(),
            ));
        }

        Ok(obj_path)
    }
}

/// `IbusFactoryService` 的内部辅助逻辑
///
/// # 设计原理
/// - 与 `#[interface]` 接口块分离：接口块内的方法会被 zbus 宏导出为 D-Bus 方法，
///   内部辅助逻辑必须置于普通 impl 块中，否则会被误当作 D-Bus 方法暴露。
impl IbusFactoryService {
    /// 为新的引擎实例分配唯一的 D-Bus 对象路径
    fn build_engine_object_path(&self) -> Result<(OwnedObjectPath, String), fdo::Error> {
        let id = self.next_engine_id.fetch_add(1, Ordering::SeqCst);
        let path_str = format!("/org/freedesktop/IBus/Engine/{}", id);
        let obj_path = OwnedObjectPath::try_from(path_str.as_str())
            .map_err(|e| fdo::Error::Failed(format!("构造引擎对象路径失败: {}", e)))?;
        Ok((obj_path, path_str))
    }

    /// 在动态对象路径上注册 Engine 与 Service 接口，返回是否注册成功
    async fn register_engine_interfaces(
        &self,
        conn: &Connection,
        obj_path: &OwnedObjectPath,
        path_str: &str,
    ) -> bool {
        let mut srv = self.engine_template.clone();
        srv.is_password = Arc::new(AtomicBool::new(false));
        srv.lock_healer = Arc::clone(&self.engine_template.lock_healer);
        let generic_srv = IbusGenericService {
            core: Arc::clone(&self.core),
            engine_path: Some(path_str.to_string()),
        };
        if let Err(e) = conn.object_server().at(obj_path, srv).await {
            warn!(
                "[微澜 IBus] 为动态路径 {} 注册 Engine 接口失败: {}",
                path_str, e
            );
            return false;
        }
        if let Err(e) = conn.object_server().at(obj_path, generic_srv).await {
            warn!(
                "[微澜 IBus] 为动态路径 {} 注册 Service 接口失败: {}",
                path_str, e
            );
        }
        debug!(
            "[微澜 IBus] 成功为新应用输入上下文动态注册 Engine 实例: {}",
            path_str
        );
        true
    }
}

/// `org.freedesktop.IBus.Service` 通用生命周期接口实现
pub struct IbusGenericService {
    pub(crate) core: Arc<Mutex<IbusSessionCore>>,
    /// 若挂载在具体引擎实例路径上则为 `Some(path)`；全局工厂则为 `None`
    pub(crate) engine_path: Option<String>,
}

#[interface(name = "org.freedesktop.IBus.Service")]
impl IbusGenericService {
    /// 响应服务对象销毁请求：按引擎实例路径隔离清理，并从 ObjectServer 卸载动态注册的 D-Bus 对象
    async fn destroy(&self, #[zbus(object_server)] server: &ObjectServer) {
        {
            let mut guard = self.core.lock();
            match self.engine_path {
                Some(ref path) => {
                    if guard.reset_context_for_path(path) {
                        debug!("[微澜 IBus] 活跃引擎实例 {} 已销毁并重置上下文", path);
                    } else {
                        debug!("[微澜 IBus] 忽略非当前活跃引擎实例 {} 的销毁重置请求", path);
                    }
                }
                None => {
                    debug!("[微澜 IBus] 收到全局 Service.Destroy 请求，重置输入法上下文。");
                    guard.reset_context();
                    guard.active_engine_path = None;
                    guard.active_window_id = None;
                    guard.next_ui_epoch();
                }
            }
        }

        if let Some(ref path) = self.engine_path {
            if let Err(e) = server.remove::<IbusEngineService, _>(path.as_str()).await {
                warn!("[微澜 IBus 警告] 卸载动态 Engine 接口 {} 失败: {}", path, e);
            }
            if let Err(e) = server.remove::<IbusGenericService, _>(path.as_str()).await {
                warn!(
                    "[微澜 IBus 警告] 卸载动态 Service 接口 {} 失败: {}",
                    path, e
                );
            }
        }
    }
}
