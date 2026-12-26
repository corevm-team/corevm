import { mirrorSummary, type MirrorReport } from '../api/haEvidence'

export default function MirrorStatus({ report }: { report: MirrorReport }) {
  const { policy, availability, quorumMissing } = mirrorSummary(report)
  return <section aria-label="RAM mirroring status" className="space-y-1 border-l-2 border-vmm-border pl-3">
    <h3 className="font-semibold">RAM mirroring · {policy}</h3>
    <p>Controller prerequisites · {availability}</p>
    {quorumMissing && <p className="text-vmm-warning">Current CoreSAN quorum proof missing. Host counts and heartbeats
      cannot establish whether a majority exists. Ask the administrator to verify a fresh quorum certificate.</p>}
    <p className="text-vmm-text-dim">Live replication is unconfirmed. A destination or a previous acknowledgement
      cannot confirm a current memory copy.</p>
  </section>
}
