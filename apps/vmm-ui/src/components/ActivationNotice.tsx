import type { ramReviewPhase } from '../api/haEvidence'

const phaseHelp = {
  de: {
    uncertain: 'Die Aktivierung ist ungeklärt. Prüfen Sie auf beiden Hosts, ob die VM aktiv ist und wer die exklusiven CoreSAN-Schreibrechte besitzt.',
    before_resume: 'Die RAM-Wiederherstellung wurde vor dem Fortsetzen der VM unterbrochen. Prüfen Sie, welcher Host die exklusiven CoreSAN-Schreibrechte besitzt.',
    activation_sent: 'Das RAM-Journal hat die Versandphase erreicht. Weder Zustellung noch Bestätigung (ACK) sind damit belegt. Prüfen Sie auf beiden Hosts, ob die VM aktiv ist und wer die exklusiven CoreSAN-Schreibrechte besitzt.',
    hold: 'Bis zur Klärung weder die Wiederherstellung wiederholen noch eine Kopie starten.',
  },
  en: {
    uncertain: 'Activation is uncertain. Check both hosts for an active VM and verify exclusive CoreSAN write access.',
    before_resume: 'RAM recovery stopped before the VM resumed. Check which host holds exclusive CoreSAN write access.',
    activation_sent: 'The RAM journal reached the send phase. This proves neither delivery nor acknowledgement (ACK). Check both hosts for an active VM and verify exclusive CoreSAN write access.',
    hold: 'Do not repeat recovery or start either copy until the review is complete.',
  },
}

export default function ActivationNotice({ phase }: { phase?: ReturnType<typeof ramReviewPhase> }) {
  const language = navigator.language.startsWith('de') ? 'de' : 'en'
  const help = phaseHelp[language]
  return <section aria-label="RAM activation" className="space-y-1 border-l-2 border-vmm-warning pl-3 wrap-anywhere">
    <div lang={language} role="alert" className="space-y-1">
      <p className="font-semibold text-vmm-warning">{help[phase ?? 'uncertain']}</p>
      <p>{help.hold}</p>
    </div>
  </section>
}
