import React from 'react';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import Header from '../layout/Header';
import NotificationPanel from './NotificationPanel';

jest.mock('../../context/NotificationContext', () => {
  const notifications = [
    {
      id: 'n1',
      title: 'Test notification',
      message: 'Something happened',
      read: false,
      createdAt: new Date().toISOString(),
    },
  ];

  return {
    useNotifications: () => ({
      notifications,
      unreadCount: 1,
      markAsRead: jest.fn(),
      markAllAsRead: jest.fn(),
      clearNotifications: jest.fn(),
    }),
    NotificationProvider: ({ children }: { children: React.ReactNode }) => (
      <>{children}</>
    ),
  };
});

jest.mock('next/link', () => {
  return function MockLink({
    children,
    href,
    ...rest
  }: {
    children: React.ReactNode;
    href: string;
    [key: string]: unknown;
  }) {
    return (
      <a href={href} {...rest}>
        {children}
      </a>
    );
  };
});

jest.mock('next/navigation', () => ({
  useRouter: () => ({
    push: jest.fn(),
    replace: jest.fn(),
    prefetch: jest.fn(),
    back: jest.fn(),
  }),
  usePathname: () => '/',
  useSearchParams: () => new URLSearchParams(),
}));

describe('Notification bell and panel keyboard accessibility', () => {
  it('opens the panel with Enter and closes it with Escape, returning focus to the trigger', async () => {
    const user = userEvent.setup();
    render(<Header />);

    const bell = screen.getByRole('button', { name: /notifications/i });
    expect(bell).toBeInTheDocument();
    expect(bell).toHaveAttribute('aria-expanded', 'false');

    bell.focus();
    expect(document.activeElement).toBe(bell);

    await user.keyboard('{Enter}');

    const panel = await screen.findByRole('dialog');
    expect(panel).toBeInTheDocument();
    expect(bell).toHaveAttribute('aria-expanded', 'true');

    const controlsId = bell.getAttribute('aria-controls');
    expect(controlsId).toBeTruthy();
    expect(panel).toHaveAttribute('id', controlsId);

    // Move focus inside the panel before pressing Escape
    const focusableInside = panel.querySelector<HTMLElement>(
      'button, [href], input, select, textarea, [tabindex]:not([tabindex="-1"])'
    );
    if (focusableInside) {
      focusableInside.focus();
    } else {
      panel.focus();
    }

    await user.keyboard('{Escape}');

    await waitFor(() => {
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    });

    expect(bell).toHaveAttribute('aria-expanded', 'false');
    expect(document.activeElement).toBe(bell);
  });

  it('opens the panel with Space and closes it with Escape, returning focus to the trigger', async () => {
    const user = userEvent.setup();
    render(<Header />);

    const bell = screen.getByRole('button', { name: /notifications/i });
    bell.focus();

    await user.keyboard(' ');

    const panel = await screen.findByRole('dialog');
    expect(panel).toBeInTheDocument();
    expect(bell).toHaveAttribute('aria-expanded', 'true');

    panel.focus();
    await user.keyboard('{Escape}');

    await waitFor(() => {
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    });

    expect(document.activeElement).toBe(bell);
  });

  it('renders the panel with an accessible dialog role when open', () => {
    const onClose = jest.fn();
    render(<NotificationPanel isOpen onClose={onClose} />);

    const panel = screen.getByRole('dialog');
    expect(panel).toBeInTheDocument();

    fireEvent.keyDown(panel, { key: 'Escape' });
    expect(onClose).toHaveBeenCalled();
  });
});