import React from 'react';

interface State {
  failed: boolean;
}

/** Keeps the app usable when one page fails to load or render (instead of a blank window). */
export class PageErrorBoundary extends React.Component<{ children: React.ReactNode }, State> {
  state: State = { failed: false };

  static getDerivedStateFromError(): State {
    return { failed: true };
  }

  render() {
    if (!this.state.failed) return this.props.children;
    return (
      <div className="empty-state" role="alert">
        <div className="empty-state-title">This page didn&apos;t load</div>
        <div className="empty-state-description">
          The app may have just been updated. Reloading usually fixes it.
        </div>
        <div className="empty-actions">
          <button type="button" className="button button-primary" onClick={() => window.location.reload()}>
            Reload
          </button>
        </div>
      </div>
    );
  }
}
