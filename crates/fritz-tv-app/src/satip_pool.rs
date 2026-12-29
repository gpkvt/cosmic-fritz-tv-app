use fritz_tv_core::TunerPool;
use std::{collections::HashMap, net::SocketAddr, sync::{Arc, Mutex}};

pub(crate) async fn shared_tuner_pool(
    pools: &Arc<Mutex<HashMap<SocketAddr, TunerPool>>>,
    server: SocketAddr,
) -> Result<TunerPool, String> {
    if let Some(pool) = pools.lock()
        .map_err(|_| "SAT>IP tuner pool registry is poisoned".to_owned())?
        .get(&server).cloned()
    {
        return Ok(pool);
    }

    // SAT>IP SDP declares the number of frontends for each delivery system.
    // Use the advertised DVB-C count exactly; do not silently substitute a
    // fixed/default number when discovery fails.
    let discovered = TunerPool::discover(server, 15000).await
        .map_err(|error| format!("Could not discover SAT>IP DVB-C tuner capacity: {error}"))?;
    let mut registry = pools.lock()
        .map_err(|_| "SAT>IP tuner pool registry is poisoned".to_owned())?;
    Ok(registry.entry(server).or_insert(discovered).clone())
}
