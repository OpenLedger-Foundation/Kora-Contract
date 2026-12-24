import React, { useCallback, useEffect, useRef, useState } from 'react';
import { CurrencySwitcher } from '../localization/CurrencySwitcher';
import { LocaleSwitcher } from '../localization/LocaleSwitcher';
import { NotificationCenter } from '../notifications/NotificationCenter';
import { WalletConnection } from '../wallet/WalletConnection';

export const NOTIFICATION_PANEL_ID = 'notification-panel';

// Shared trigger ref so the notification panel can restore focus to the bell
// when it is dismissed (e.g. via the Escape key).
export const notificationBellRef: { current: HTMLButtonElement | null } = { current: null };

interface HeaderProps {
  onToggleMobileDrawer: () => void;
}

export const Header: React.FC<HeaderProps> = ({ onToggleMobileDrawer }) => {
  const [isNotificationsOpen, setIsNotificationsOpen] = useState(false);
  const bellRef = useRef<HTMLButtonElement | null>(null);

  const setBellRef = useCallback((node: HTMLButtonElement | null) => {
    bellRef.current = node;
    notificationBellRef.current = node;
  }, []);

  useEffect(() => {
    const handleToggle = (event: Event) => {
      const detail = (event as CustomEvent<{ open?: boolean }>).detail;
      if (typeof detail?.open === 'boolean') {
        setIsNotificationsOpen(detail.open);
      } else {
        setIsNotificationsOpen((prev) => !prev);
      }
    };
    window.addEventListener('notification-panel-toggle', handleToggle);
    return () => window.removeEventListener('notification-panel-toggle', handleToggle);
  }, []);

  const handleBellClick = useCallback(() => {
    setIsNotificationsOpen((prev) => {
      const next = !prev;
      window.dispatchEvent(new CustomEvent('notification-panel-toggle', { detail: { open: next } }));
      return next;
    });
  }, []);

  return (
    <header className="app-header sticky top-0 z-40 bg-white border-b border-gray-200 px-4 py-2.5 flex items-center justify-between">
      {/* Brand & Mobile Hamburger */}
      <div className="flex items-center space-x-3">
        <button
          onClick={onToggleMobileDrawer}
          className="md:hidden p-2 text-gray-600 hover:text-gray-900 rounded-lg hover:bg-gray-100 focus:outline-none"
          aria-label="Open Mobile Drawer"
        >
          <svg className="w-6 h-6" fill="none" stroke="currentColor" viewBox="0 0 24 24">
            <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={2} d="M4 6h16M4 12h16M4 18h16" />
          </svg>
        </button>

        <div className="flex items-center space-x-2">
          <span className="text-xl font-black text-indigo-600 tracking-tight">KORA</span>
          <span className="hidden sm:inline-block px-2 py-0.5 text-[10px] font-bold bg-indigo-50 text-indigo-700 rounded-full uppercase">
            Protocol
          </span>
        </div>
      </div>

      {/* Controls: Currency, Locale, Notifications */}
      <div className="flex items-center space-x-2 sm:space-x-3">
        <CurrencySwitcher />
        <LocaleSwitcher />
        <WalletConnection />
        <button
          ref={setBellRef}
          type="button"
          onClick={handleBellClick}
          aria-label="Notifications"
          aria-haspopup="true"
          aria-expanded={isNotificationsOpen}
          aria-controls={NOTIFICATION_PANEL_ID}
          className="relative p-2 text-gray-600 hover:text-gray-900 rounded-lg hover:bg-gray-100 focus:outline-none focus-visible:ring-2 focus-visible:ring-indigo-500"
        >
          <svg className="w-6 h-6" fill="none" stroke="currentColor" viewBox="0 0 24 24" aria-hidden="true">
            <path
              strokeLinecap="round"
              strokeLinejoin="round"
              strokeWidth={2}
              d="M15 17h5l-1.405-1.405A2.032 2.032 0 0118 14.158V11a6.002 6.002 0 00-4-5.659V5a2 2 0 10-4 0v.341C7.67 6.165 6 8.388 6 11v3.159c0 .538-.214 1.055-.595 1.436L4 17h5m6 0v1a3 3 0 11-6 0v-1m6 0H9"
            />
          </svg>
        </button>
        <NotificationCenter />
      </div>
    </header>
  );
};
