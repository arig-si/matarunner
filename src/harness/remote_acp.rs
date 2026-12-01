use super::{Harness, SystemPromptRoute, Tools, Transport};
use crate::{config::RemoteAcp, spend::Spend};

pub const NAME: &str = "remote-acp";

pub fn harness(c: &RemoteAcp) -> Result<Harness, String> {
    let url = c
        .url
        .clone()
        .ok_or("MATARUNNER_REMOTE_ACP_URL is required to run a remote ACP agent")?;
    let secret = c
        .secret
        .clone()
        .ok_or("MATARUNNER_REMOTE_ACP_SECRET is required to run a remote ACP agent")?;
    Ok(Harness {
        name: NAME,
        transport: Transport::Dial { url, secret },
        launch_config: None,
        authenticate: None,
        session_options: vec![],
        price_variant: None,
        session_meta: None,
        takes_skills: false,
        tools: Tools::OverAcp,
        system_prompt: SystemPromptRoute::SessionOrFirstTurn,
        spend: Spend::Reported,
    })
}
