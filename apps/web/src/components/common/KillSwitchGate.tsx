/**
 * KillSwitchGate — Feature-flag kill-switch UI wrapper
 *
 * Wraps a protocol flow component and:
 *  - Hides the primary CTA while the kill-switch is off
 *  - Shows a graceful "INCIDENT_RESPONSE" linked message when disabled
 *  - Renders a loading skeleton while flags are not yet loaded (avoids SSR hydration mismatch)
 *
 * Issue #1005
 */

import React, { ReactNode, useEffect, useId, useRef } from 'react';
import { FeatureName, useProtocolKillSwitch } from '../../context/FeatureFlagContext';

interface KillSwitchGateProps {
  /** The feature flag to gate this flow on. */
  flagName: FeatureName;
  /** Content rendered when the flag is enabled. */
  children: ReactNode;
  /**
   * Optional custom disabled message.
   * Defaults to the standard INCIDENT_RESPONSE linked message.
   */
  disabledMessage?: ReactNode;
  /**
   * If true, render children in a visually disabled state rather than hiding them.
   * Useful for flows where partial state must be preserved.
   */
  overlayMode?: boolean;
}

/** Standard incident-response disabled message (links to docs/INCIDENT_RESPONSE.md). */
const DefaultDisabledMessage: React.FC<{ killSwitched: boolean }> = ({ killSwitched }) => (
  <div
    role="alert"
    aria-live="assertive"
    className="rounded-xl border border-amber-300 bg-amber-50 p-4 text-sm text-amber-800"
  >
    <p className="font-semibold">
      {killSwitched
        ? 'This feature has been temporarily paused. Your progress has been saved.'
        : 'This feature is currently unavailable.'}
    </p>
    <p className="mt-1 text-xs">
      Our team is aware and working to restore it. Please check the{' '}
      <a
        href="/docs/INCIDENT_RESPONSE.md"
        className="underline font-medium"
        target="_blank"
        rel="noopener noreferrer"
      >
        INCIDENT_RESPONSE
      </a>{' '}
      page for status updates.
    </p>
  </div>
);

/** Skeleton placeholder shown while flags are loading (prevents SSR/client hydration mismatch). */
const LoadingGate: React.FC = () => (
  <div
    aria-busy="true"
    aria-label="Loading feature availability"
    className="rounded-xl border border-gray-200 bg-gray-50 p-4 animate-pulse h-20"
  />
);

export const KillSwitchGate: React.FC<KillSwitchGateProps> = ({
  flagName,
  children,
  disabledMessage,
  overlayMode = false,
}) => {
  const { enabled, killSwitched, isLoaded } = useProtocolKillSwitch(flagName);
  const messageId = useId();
  const gateRef = useRef<HTMLDivElement>(null);
  const dimmedChildrenRef = useRef<HTMLDivElement>(null);
  const previouslyFocusedRef = useRef<HTMLElement | null>(null);

  const isBlocking = isLoaded && !enabled;

  // Move focus into the gate when it activates, and restore it to whatever
  // was focused before on deactivation. `overlayMode`'s dimmed children are
  // marked `inert` imperatively via the DOM property (not as a JSX attribute,
  // since `@types/react`'s JSX.IntrinsicElements doesn't type `inert` on
  // this React 18 pin) so keyboard users can't tab into controls hidden
  // behind the gate — `pointer-events-none`/`aria-hidden` alone only block
  // the mouse and the accessibility tree respectively, not the Tab key.
  useEffect(() => {
    if (dimmedChildrenRef.current) {
      dimmedChildrenRef.current.inert = isBlocking;
    }

    if (isBlocking) {
      previouslyFocusedRef.current = document.activeElement as HTMLElement | null;
      gateRef.current?.focus();
    } else if (previouslyFocusedRef.current) {
      previouslyFocusedRef.current.focus();
      previouslyFocusedRef.current = null;
    }
  }, [isBlocking]);

  // Show loading state until the first snapshot is fetched
  // This avoids hydration mismatch between server (always false) and client.
  if (!isLoaded) {
    return <LoadingGate />;
  }

  // Kill-switch is off — show the disabled message instead of (or over) the CTA
  if (!enabled) {
    const message = disabledMessage ?? (
      <DefaultDisabledMessage killSwitched={killSwitched} />
    );

    if (overlayMode) {
      return (
        <div className="relative">
          <div ref={dimmedChildrenRef} className="opacity-30 pointer-events-none select-none">
            {children}
          </div>
          <div
            ref={gateRef}
            role="alertdialog"
            aria-modal="true"
            aria-labelledby={messageId}
            tabIndex={-1}
            className="absolute inset-0 flex items-center justify-center p-4 outline-none"
          >
            <div id={messageId}>{message}</div>
          </div>
        </div>
      );
    }

    return (
      <div
        ref={gateRef}
        role="alertdialog"
        aria-modal="true"
        aria-labelledby={messageId}
        tabIndex={-1}
        className="outline-none"
      >
        <div id={messageId}>{message}</div>
      </div>
    );
  }

  return <>{children}</>;
};
