import { Component, type ErrorInfo, type ReactNode } from 'react';
import { getT, useLang } from '../i18n';
import { Icon } from './Icon';

const t = getT('app');

interface ViewErrorBoundaryProps {
  resetKey: unknown;
  children: ReactNode;
}

interface ViewErrorBoundaryState {
  error: Error | null;
}

/** Normalize any thrown value (including falsy values, strings, or plain objects) into a non-null Error. */
export function normalizeBoundaryError(error: unknown): Error {
  if (error instanceof Error) return error;
  if (typeof error === 'string') return new Error(error.trim() ? error : 'Unknown error');
  if (error && typeof error === 'object' && 'message' in error && typeof (error as { message?: unknown }).message === 'string') {
    const msg = (error as { message: string }).message.trim();
    return new Error(msg || 'Unknown error');
  }
  if (error == null) return new Error('Unknown error');
  try {
    const serialized = typeof error === 'object' ? JSON.stringify(error) : String(error);
    return new Error(serialized || 'Unknown error');
  } catch {
    return new Error(String(error) || 'Unknown error');
  }
}

function ViewErrorFallback({ error, onRetry }: { error: Error; onRetry: () => void }) {
  useLang();
  return (
    <div
      className="page"
      role="alert"
      style={{
        display: 'flex',
        flexDirection: 'column',
        alignItems: 'flex-start',
        justifyContent: 'center',
        gap: 10,
        maxWidth: 520,
        margin: '0 auto',
      }}
    >
      <div style={{ display: 'flex', alignItems: 'center', gap: 8, fontWeight: 600, fontSize: 15 }}>
        <Icon name="alert" size={16} />
        <span>{t('viewErrorTitle')}</span>
      </div>
      <div className="muted" style={{ fontSize: 13, lineHeight: 1.5 }}>
        {t('viewErrorDesc')}
      </div>
      {error.message && (
        <pre
          className="muted"
          style={{
            margin: 0,
            padding: '8px 10px',
            borderRadius: 6,
            background: 'var(--bg-subtle, rgba(127,127,127,0.08))',
            fontSize: 12,
            maxWidth: '100%',
            overflowX: 'auto',
            whiteSpace: 'pre-wrap',
            wordBreak: 'break-word',
          }}
        >
          {error.message}
        </pre>
      )}
      <button type="button" className="btn" onClick={onRetry}>
        {t('viewErrorRetry')}
      </button>
    </div>
  );
}

/** Isolates unexpected render/effect failures inside a single route view so the app shell never turns into a blank screen. */
export class ViewErrorBoundary extends Component<ViewErrorBoundaryProps, ViewErrorBoundaryState> {
  state: ViewErrorBoundaryState = { error: null };

  static getDerivedStateFromError(error: unknown): ViewErrorBoundaryState {
    return { error: normalizeBoundaryError(error) };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    console.error('[ViewErrorBoundary]', error, info.componentStack);
  }

  componentDidUpdate(prevProps: ViewErrorBoundaryProps) {
    if (this.state.error && !Object.is(prevProps.resetKey, this.props.resetKey)) {
      this.setState({ error: null });
    }
  }

  private handleRetry = () => {
    this.setState({ error: null });
  };

  render() {
    if (this.state.error) {
      return <ViewErrorFallback error={this.state.error} onRetry={this.handleRetry} />;
    }
    return this.props.children;
  }
}
