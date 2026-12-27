//! Pour gagner de l'énergie, macOS réveille en retard les fils qui dorment et ralentit les
//! applications en arrière-plan. Un enregistrement a une image à prendre à heure fixe.

use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_foundation::{NSActivityOptions, NSProcessInfo, ns_string};

/// Tant qu'elle existe, macOS réveille à l'heure. À créer sur le fil qui enregistre.
pub(super) struct Urgency(Retained<ProtocolObject<dyn NSObjectProtocol>>);

impl Urgency {
    pub fn declare() -> Self {
        prefer_this_thread();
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

fn prefer_this_thread() {
    // SAFETY: ne change que le fil courant ; un refus le laisse comme il était.
    let _ = unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0)
    };
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    /// Retard moyen et pire retard au réveil, à 60 réveils par seconde.
    fn lag() -> (Duration, Duration) {
        let start = Instant::now();
        let (mut sum, mut worst) = (Duration::ZERO, Duration::ZERO);
        for at in 1..=180u32 {
            let due = start + Duration::from_secs(1) * at / 60;
            crate::capture::sleep_until(due);
            sum += due.elapsed();
            worst = worst.max(due.elapsed());
        }
        (sum / 180, worst)
    }

    #[test]
    #[ignore = "mesure les réveils de cette machine"]
    fn pace() {
        std::thread::spawn(|| println!("réveil ordinaire : {:?}", lag()))
            .join()
            .expect("fil");
        std::thread::spawn(|| {
            prefer_this_thread();
            println!("réveil d'un fil prioritaire : {:?}", lag());
        })
        .join()
        .expect("fil");
        std::thread::spawn(|| {
            let _urgency = Urgency::declare();
            println!("réveil pendant un enregistrement : {:?}", lag());
        })
        .join()
        .expect("fil");
    }
}
