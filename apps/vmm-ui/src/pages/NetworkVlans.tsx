/** VLAN Configuration — manage VLAN tags and trunk ports. */
import Card from '../components/Card'
import Button from '../components/Button'
import PageHeader from '../components/PageHeader'
import EmptyState from '../components/EmptyState'
import { Plus, Layers } from 'lucide-react'

export default function NetworkVlans() {
  return (
    <div className="space-y-6">
      <PageHeader
        title="VLAN Configuration"
        subtitle="Manage 802.1Q VLAN tags, trunk ports, and traffic segmentation"
        actions={<Button variant="primary" icon={<Plus size={14} />}>Create VLAN</Button>}
      />

      <Card>
        <EmptyState
          icon={Layers}
          title="No VLANs Configured"
          description="VLANs allow you to segment network traffic for security and performance. Create a VLAN to assign virtual machines to isolated network segments."
        />
      </Card>
    </div>
  )
}
