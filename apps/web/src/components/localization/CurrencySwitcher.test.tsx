import React from 'react';
import { render, screen, fireEvent } from '@testing-library/react';
import { describe, it, expect } from 'vitest';
import CurrencySwitcher from './CurrencySwitcher';
import { CurrencyProvider } from '../../context/CurrencyContext';

describe('CurrencySwitcher', () => {
  it('exposes the selected currency via aria-pressed and updates on selection', () => {
    render(
      <CurrencyProvider>
        <CurrencySwitcher />
      </CurrencyProvider>
    );

    const group = screen.getByRole('group', { name: /currency/i });
    expect(group).toBeInTheDocument();

    const options = screen.getAllByRole('button');
    expect(options.length).toBeGreaterThan(1);

    const pressed = options.filter(
      (option) => option.getAttribute('aria-pressed') === 'true'
    );
    expect(pressed).toHaveLength(1);

    const initiallyPressed = pressed[0];
    const nextOption = options.find((option) => option !== initiallyPressed);
    expect(nextOption).toBeDefined();

    fireEvent.click(nextOption as HTMLElement);

    const pressedAfter = options.filter(
      (option) => option.getAttribute('aria-pressed') === 'true'
    );
    expect(pressedAfter).toHaveLength(1);
    expect(pressedAfter[0]).toBe(nextOption);
    expect(initiallyPressed.getAttribute('aria-pressed')).toBe('false');
  });
});