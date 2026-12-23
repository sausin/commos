//! IVR menus.

use super::*;
use super::call::{Call, Next};
use crate::control::dest::Dest;
use crate::control::routing::Outcome;
use crate::sip::g711::{self, G711};
use crate::sip::ivr::{self, IvrConfig, IvrOutcome};
use commos_core::entities::ivr::Ivr;

impl Call {
    /// Play a menu and go where the caller chooses.
    pub(super) async fn menu(&mut self, id: Uuid) -> Next {
        let menu = match self.server.svc.ivrs.get(self.server.cfg.tenant, id).await {
            Ok(m) => m,
            Err(e) => {
                tracing::error!(call_id = %self.id, %id, error = %e, "menu not found");
                return self.unobtainable(404, "Not Found", Outcome::Failed("NO_SUCH_MENU")).await;
            }
        };
        let g = match self.answer().await {
            Ok(g) => g,
            Err(next) => return next,
        };
        let cfg = IvrConfig::from_ivr(
            self.menu_prompt(&menu, g).await,
            g,
            self.caller.te_pt,
            &menu.options,
            menu.timeout_ms,
            menu.invalid_action.as_deref(),
        );
        let me = self.caller.dialog.id;
        let running = ivr::run_ivr(&mut self.caller.media, &cfg, &mut self.keys);
        match self.inbox.during(me, running).await {
            Ok(IvrOutcome::Selected { digit, destination }) => {
                tracing::info!(call_id = %self.id, %digit, %destination, "menu choice");
                Next::Go(Dest::parse(&destination))
            }
            Ok(outcome) => {
                tracing::info!(call_id = %self.id, ?outcome, "no usable menu choice");
                Next::End(Outcome::Ended("NORMAL"))
            }
            Err(next) => next,
        }
    }

    /// The menu's recorded prompt, or a tone so the caller can tell it is live.
    async fn menu_prompt(&self, menu: &Ivr, g: G711) -> Vec<u8> {
        if let Some(id) = menu.prompt_object_id {
            match self.server.svc.objects.get_bytes(self.server.cfg.tenant, id).await {
                // Prompts are kept as μ-law.
                Ok((_, bytes)) => return g711::transcode_ulaw(&bytes, g),
                Err(e) => tracing::warn!(error = %e, %id, "menu prompt missing; using a tone"),
            }
        }
        g711::beep(400, g)
    }
}
