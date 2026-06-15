import { Component, type ReactNode } from 'react'
import { AlertTriangle, RotateCw } from 'lucide-react'

interface Props {
  children: ReactNode
  /** Optional label so the fallback can name the area that failed. */
  scope?: string
}

interface State {
  error: Error | null
}

/**
 * Catches render/lifecycle errors in its subtree and shows a recoverable
 * fallback instead of unmounting the whole React tree to a blank page.
 */
export default class ErrorBoundary extends Component<Props, State> {
  state: State = { error: null }

  static getDerivedStateFromError(error: Error): State {
    return { error }
  }

  componentDidCatch(error: Error, info: unknown) {
    // Keep details in the console for debugging; never surface raw stacks to users.
    console.error('[ErrorBoundary]', this.props.scope ?? '', error, info)
  }

  handleReset = () => this.setState({ error: null })

  render() {
    if (this.state.error) {
      return (
        <div className="flex flex-col items-center justify-center gap-4 p-8 text-center min-h-[40vh]">
          <div className="flex h-12 w-12 items-center justify-center rounded-full bg-vmm-danger/15 text-vmm-danger">
            <AlertTriangle size={24} />
          </div>
          <div>
            <h2 className="text-lg font-semibold text-vmm-text">Something went wrong</h2>
            <p className="mt-1 text-sm text-vmm-text-muted">
              {this.props.scope ? `The ${this.props.scope} view ` : 'This view '}
              hit an unexpected error. You can retry or reload the page.
            </p>
          </div>
          <div className="flex items-center gap-3">
            <button
              onClick={this.handleReset}
              className="inline-flex items-center gap-2 rounded-lg bg-vmm-accent px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-vmm-accent-hover cursor-pointer"
            >
              <RotateCw size={15} /> Try again
            </button>
            <button
              onClick={() => window.location.reload()}
              className="inline-flex items-center gap-2 rounded-lg border border-vmm-border px-4 py-2 text-sm font-medium text-vmm-text-dim transition-colors hover:text-vmm-text hover:border-vmm-border-light cursor-pointer"
            >
              Reload
            </button>
          </div>
        </div>
      )
    }
    return this.props.children
  }
}
