//! Pour gagner de l'énergie, macOS réveille en retard les fils qui dorment, jusqu'à 60 ms dans un
//! programme lancé par un service, et ralentit les applications en arrière-plan. Un enregistrement
//! a une image à prendre à heure fixe.

use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_core_audio::AudioConvertNanosToHostTime;
use objc2_foundation::{NSActivityOptions, NSProcessInfo, ns_string};

/// Tant qu'elle existe, macOS réveille à l'heure. À créer sur le fil qui enregistre.
pub(super) struct Urgency(Retained<ProtocolObject<dyn NSObjectProtocol>>);

impl Urgency {
    pub fn declare() -> Self {
        // Provisoire.
        if std::env::var_os("ESSAI_SANS_RT").is_none() {
            wake_on_time();
        }
        // Le Mac garde le droit de s'endormir quand plus personne ne s'en sert.
        let options = NSActivityOptions::UserInitiatedAllowingIdleSystemSleep
            | NSActivityOptions::LatencyCritical;
        let info = NSProcessInfo::processInfo();
        Self(info.beginActivityWithOptions_reason(options, ns_string!("Enregistrement de l'écran")))
    }
}

impl Drop for Urgency {
    fn drop(&mut self) {
        // SAFETY: cette activité vient de `beginActivity` et ne finit qu'une fois.
        unsafe { NSProcessInfo::processInfo().endActivity(&self.0) };
    }
}

/// Passe le fil courant en temps réel. Les priorités ordinaires n'avancent pas les réveils.
fn wake_on_time() {
    // SAFETY: simple conversion d'unités.
    let clock = |ms: u64| unsafe { AudioConvertNanosToHostTime(ms * 1_000_000) } as u32;
    let mut policy = libc::thread_time_constraint_policy {
        period: 0,
        computation: clock(2),
        constraint: clock(8),
        preemptible: 1,
    };
    // SAFETY: ne change que le fil courant, avec une structure de la taille annoncée ; un refus
    // le laisse comme il était.
    let _ = unsafe {
        libc::thread_policy_set(
            libc::pthread_mach_thread_np(libc::pthread_self()),
            libc::THREAD_TIME_CONSTRAINT_POLICY as libc::thread_policy_flavor_t,
            (&raw mut policy).cast(),
            libc::THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        )
    };
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    /// Retard moyen au réveil, à 60 réveils par seconde.
    fn lag() -> Duration {
        let start = Instant::now();
        let late = (1..=120u32).map(|at| {
            let due = start + Duration::from_secs(1) * at / 60;
            crate::capture::sleep_until(due);
            due.elapsed()
        });
        late.sum::<Duration>() / 120
    }

    #[test]
    #[ignore = "dépend de la charge de la machine"]
    fn a_recording_wakes_on_time() {
        println!("réveil ordinaire : {:?}", lag());
        let _urgency = Urgency::declare();
        let late = lag();
        println!("réveil pendant un enregistrement : {late:?}");
        assert!(late < Duration::from_millis(4), "réveils en retard");
    }
}
