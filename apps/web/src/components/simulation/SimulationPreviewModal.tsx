import React, { useEffect, useRef, useState } from 'react';
import { useTransactionSimulation } from '../../context/SimulationContext';
import { useI18n } from '../../context/LocaleContext';
import { SimulationResultView } from './SimulationResultView';

const FOCUSABLE_SELECTOR =
  'a[href], button:not([disabled]), textarea:not([disabled]), input:not([disabled]), select:not([disabled]), [tabindex]:not([tabindex="-1"])';

export const SimulationPreviewModal: React.FC = () => {
  const { activeSimulation, clearSimulation, confirmAndSign } = useTransactionSimulation();
  const { t } = useI18n();
  const [isSigning, setIsSigning] = useState<boolean>(false);
  const [signedTxHash, setSignedTxHash] = useState<string | null>(null);
  const modalRef = useRef<HTMLDivElement | null>(null);
  const previouslyFocusedRef = useRef<HTMLElement | null>(null);
  const isOpen = Boolean(activeSimulation);

  useEffect(() => {
    if (!isOpen) return;

    previouslyFocusedRef.current =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;

    const modalEl = modalRef.current;
    if (modalEl) {
      const focusable = modalEl.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR);
      if (focusable.length > 0) {
        focusable[0].focus();
      } else {
        modalEl.focus();
      }
    }

    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.preventDefault();
        clearSimulation();
        return;
      }

      if (event.key === 'Tab' && modalRef.current) {
        const focusable = Array.from(
          modalRef.current.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)
        ).filter((el) => el.offsetParent !== null || el === document.activeElement);

        if (focusable.length === 0) {
          event.preventDefault();
          modalRef.current.focus();
          return;
        }

        const first = focusable[0];
        const last = focusable[focusable.length - 1];
        const active = document.activeElement;

        if (event.shiftKey) {
          if (active === first || !modalRef.current.contains(active)) {
            event.preventDefault();
            last.focus();
          }
        } else if (active === last || !modalRef.current.contains(active)) {
          event.preventDefault();
          first.focus();
        }
      }
    };

    document.addEventListener('keydown', handleKeyDown);
    return () => {
      document.removeEventListener('keydown', handleKeyDown);
    };
  }, [isOpen, clearSimulation]);

  useEffect(() => {
    if (isOpen) return;
    const previous = previouslyFocusedRef.current;
    if (previous && document.contains(previous)) {
      previous.focus();
    }
    previouslyFocusedRef.current = null;
  }, [isOpen]);

  if (!activeSimulation) return null;
=======

  const handleConfirm = async () => {
    setIsSigning(true);
    try {
      const { txHash } = await confirmAndSign();
      setSignedTxHash(txHash);
    } catch (e) {
      console.error(e);
    } finally {
      setIsSigning(false);
    }
  };

  return (
    <div
      className="simulation-modal-overlay fixed inset-0 z-50 overflow-y-auto bg-gray-900 bg-opacity-75 flex items-center justify-center p-4"
      role="dialog"
      aria-modal="true"
      aria-labelledby="simulation-preview-title"
      ref={modalRef}
      tabIndex={-1}
    >
      <div className="simulation-modal w-full max-w-lg bg-white rounded-2xl shadow-2xl overflow-hidden animate-in fade-in zoom-in duration-200">
        {/* Header */}
        <div className="p-4 bg-gray-900 text-white flex justify-between items-center">
          <h3 id="simulation-preview-title" className="text-base font-semibold">
            {t('sim.preview_title')}
          </h3>
          <button
            onClick={clearSimulation}
            className="text-gray-400 hover:text-white text-xl font-bold"
            aria-label="Close Simulation Modal"
          >
            ×
          </button>
        </div>

        {/* Content */}
        <div className="p-5">
          {signedTxHash ? (
            <div className="text-center py-6">
              <div className="text-4xl mb-2">🎉</div>
              <h4 className="text-base font-bold text-gray-900">Transaction Executed Successfully!</h4>
              <p className="text-xs text-gray-500 mt-1 font-mono break-all">{signedTxHash}</p>
              <button
                onClick={clearSimulation}
                className="mt-6 px-5 py-2 bg-indigo-600 text-white text-sm font-semibold rounded-xl hover:bg-indigo-700"
              >
                Close
              </button>
            </div>
          ) : (
            <>
              <SimulationResultView simulation={activeSimulation} />

              {/* Action buttons */}
              <div className="mt-6 flex space-x-3">
                <button
                  onClick={clearSimulation}
                  disabled={isSigning}
                  className="flex-1 py-2.5 border border-gray-300 text-gray-700 text-xs font-semibold rounded-xl hover:bg-gray-50 transition-colors"
                >
                  {t('sim.cancel')}
                </button>
                <button
                  onClick={handleConfirm}
                  disabled={!activeSimulation.success || isSigning}
                  className={`flex-1 py-2.5 text-white text-xs font-semibold rounded-xl transition-colors ${
                    activeSimulation.success
                      ? 'bg-indigo-600 hover:bg-indigo-700'
                      : 'bg-gray-300 cursor-not-allowed'
                  }`}
                >
                  {isSigning ? 'Signing...' : t('sim.confirm')}
                </button>
              </div>
            </>
          )}
        </div>
      </div>
    </div>
  );
};
