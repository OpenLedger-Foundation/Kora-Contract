import React from 'react';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import { describe, it, expect, beforeEach, vi } from 'vitest';
import LocaleSwitcher from './LocaleSwitcher';
import { LocaleProvider } from '../../context/LocaleContext';

// Mock any network or storage side effects that the provider might trigger.
beforeEach(() => {
  window.localStorage.clear();
  vi.restoreAllMocks();
});

const renderSwitcher = () =>
  render(
    <LocaleProvider>
      <LocaleSwitcher />
    </LocaleProvider>,
  );

describe('LocaleSwitcher', () => {
  it('exposes an accessible name for the option group', () => {
    renderSwitcher();

    const group = screen.getByRole('group', { name: /locale/i });
    expect(group).toBeInTheDocument();
  });

  it('marks exactly one option as pressed, matching the initial locale', () => {
    renderSwitcher();

    const pressedOptions = screen
      .getAllByRole('button')
      .filter((button) => button.getAttribute('aria-pressed') === 'true');

    expect(pressedOptions).toHaveLength(1);
  });

  it('moves the pressed state to the newly selected locale', async () => {
    renderSwitcher();

    const buttons = screen.getAllByRole('button');
    const initiallyPressed = buttons.find(
      (button) => button.getAttribute('aria-pressed') === 'true',
    );
    expect(initiallyPressed).toBeDefined();

    const target = buttons.find(
      (button) => button.getAttribute('aria-pressed') === 'false',
    );
    expect(target).toBeDefined();

    fireEvent.click(target as HTMLElement);

    await waitFor(() => {
      const pressedAfter = screen
        .getAllByRole('button')
        .filter((button) => button.getAttribute('aria-pressed') === 'true');

      expect(pressedAfter).toHaveLength(1);
      expect(pressedAfter[0]).toBe(target);
    });
  });
});