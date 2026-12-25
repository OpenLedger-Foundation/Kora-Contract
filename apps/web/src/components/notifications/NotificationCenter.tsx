import React from 'react';
import { useNotificationActions, useNotificationState } from '../../context/NotificationContext';
import { NotificationPanel } from './NotificationPanel';

export const NotificationCenter: React.FC = () => {
  // Only subscribe to the volatile count — this component does not need the
  // full notifications array or any action state.
  const { unreadCount } = useNotificationState();
  // Stable action callbacks; this hook never triggers a re-render on its own.
  const { setIsOpen } = useNotificationActions();

  const unreadLabel = unreadCount === 1 ? '1 unread' : `${unreadCount} unread`;

  return (
    <>
      <button
        onClick={() => setIsOpen(true)}
        className="notification-bell-btn relative p-2 text-gray-600 hover:text-indigo-600 focus:outline-none rounded-full hover:bg-gray-100"
        aria-label={`Notifications, ${unreadLabel}`}
      >
        <svg className="w-6 h-6" fill="none" stroke="currentColor" viewBox="0 0 24 24" aria-hidden="true">
          <path
            strokeLinecap="round"
            strokeLinejoin="round"
            strokeWidth={2}
            d="M15 17h5l-1.405-1.405A2.032 2.032 0 0118 14.158V11a6.002 6.002 0 00-4-5.659V5a2 2 0 10-4 0v.341C7.67 6.165 6 8.388 6 11v3.159c0 .538-.214 1.055-.595 1.436L4 17h5m6 0v1a3 3 0 11-6 0v-1m6 0H9"
          />
        </svg>

        {unreadCount > 0 && (
          <span
            className="unread-badge absolute top-1 right-1 flex h-4 w-4 items-center justify-center rounded-full bg-red-500 text-[10px] font-bold text-white"
            aria-hidden="true"
          >
            {unreadCount > 9 ? '9+' : unreadCount}
          </span>
        )}
      </button>

      <span className="sr-only" role="status" aria-live="polite" aria-atomic="true">
        {unreadCount > 0 ? `You have ${unreadLabel} notifications` : 'No unread notifications'}
      </span>

      <NotificationPanel />
    </>
  );
};