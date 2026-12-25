import React from 'react';
import { NavTab } from './Navigation';
import { useI18n } from '../../context/LocaleContext';

interface MobileDrawerProps {
  isOpen: boolean;
  onClose: () => void;
  activeTab: NavTab;
  onTabChange: (tab: NavTab) => void;
  triggerRef?: React.RefObject<HTMLElement>;
}

const FOCUSABLE_SELECTOR =
  'a[href], button:not([disabled]), textarea:not([disabled]), input:not([disabled]), select:not([disabled]), [tabindex]:not([tabindex="-1"])';

export const MobileDrawer: React.FC<MobileDrawerProps> = ({
  isOpen,
  onClose,
  activeTab,
  onTabChange,
  triggerRef,
}) => {
  const { t } = useI18n();
  const drawerRef = React.useRef<HTMLDivElement>(null);
  const previouslyFocusedRef = React.useRef<HTMLElement | null>(null);

  const getFocusableElements = (): HTMLElement[] => {
    const container = drawerRef.current;
    if (!container) return [];
    return Array.from(container.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)).filter(
      (el) => el.offsetParent !== null || el === document.activeElement
    );
  };

  React.useEffect(() => {
    if (!isOpen) return;

    previouslyFocusedRef.current =
      (document.activeElement as HTMLElement | null) ?? null;

    const focusable = getFocusableElements();
    if (focusable.length > 0) {
      focusable[0].focus();
    } else {
      drawerRef.current?.focus();
    }

    return () => {
      const target = triggerRef?.current ?? previouslyFocusedRef.current;
      if (target && typeof target.focus === 'function') {
        target.focus();
      }
    };
  }, [isOpen, triggerRef]);

  const handleKeyDown = (event: React.KeyboardEvent<HTMLDivElement>) => {
    if (event.key === 'Escape') {
      event.stopPropagation();
      onClose();
      return;
    }

    if (event.key === 'Tab') {
      const focusable = getFocusableElements();
      if (focusable.length === 0) {
        event.preventDefault();
        drawerRef.current?.focus();
        return;
      }

      const first = focusable[0];
      const last = focusable[focusable.length - 1];
      const active = document.activeElement as HTMLElement | null;

      if (event.shiftKey) {
        if (active === first || !drawerRef.current?.contains(active)) {
          event.preventDefault();
          last.focus();
        }
      } else if (active === last || !drawerRef.current?.contains(active)) {
        event.preventDefault();
        first.focus();
      }
    }
  };

  if (!isOpen) return null;

  const NAV_ITEMS: Array<{ id: NavTab; labelKey: string; icon: string }> = [
    { id: 'marketplace', labelKey: 'nav.marketplace', icon: '🏪' },
    { id: 'submit', labelKey: 'flow.submit_invoice', icon: '📄' },
    { id: 'funding', labelKey: 'nav.funding', icon: '💸' },
    { id: 'repayment', labelKey: 'nav.repayment', icon: '💳' },
  ];

  return (
    <div className="mobile-drawer-overlay fixed inset-0 z-50 bg-gray-900 bg-opacity-75 flex">
      <div
        ref={drawerRef}
        role="dialog"
        aria-modal="true"
        aria-label="KORA Menu"
        tabIndex={-1}
        onKeyDown={handleKeyDown}
        className="mobile-drawer relative w-4/5 max-w-xs bg-white h-full shadow-2xl flex flex-col p-4"
      >
        <div className="flex items-center justify-between border-b pb-3 mb-4">
          <span className="text-lg font-black text-indigo-600">KORA Menu</span>
          <button
            onClick={onClose}
            className="text-gray-500 hover:text-gray-900 text-2xl font-bold"
            aria-label="Close Mobile Menu"
          >
            ×
          </button>
        </div>

        <div className="flex-1 space-y-2">
          {NAV_ITEMS.map((item) => {
            const isActive = activeTab === item.id;
            return (
              <button
                key={item.id}
                onClick={() => {
                  onTabChange(item.id);
                  onClose();
                }}
                className={`flex items-center space-x-3 px-3 py-3 rounded-xl text-sm font-semibold transition-colors w-full text-left ${
                  isActive ? 'bg-indigo-600 text-white' : 'text-gray-700 hover:bg-gray-100'
                }`}
              >
                <span className="text-xl">{item.icon}</span>
                <span>{t(item.labelKey)}</span>
              </button>
            );
          })}
        </div>
      </div>
      <div className="flex-1" onClick={onClose} aria-hidden="true" />
    </div>
  );
};
