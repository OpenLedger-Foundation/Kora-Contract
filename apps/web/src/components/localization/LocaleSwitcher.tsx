import React from 'react';
import { SUPPORTED_LOCALES, useI18n } from '../../context/LocaleContext';
import { SupportedLocale } from '../../types/i18n';

export const LocaleSwitcher: React.FC = () => {
  const { locale, setLocale } = useI18n();

  return (
    <div className="locale-switcher relative inline-block text-left">
      <div
        role="group"
        aria-label="Select Language Locale"
        className="inline-flex flex-wrap gap-1"
      >
        {(Object.keys(SUPPORTED_LOCALES) as SupportedLocale[]).map((locKey) => {
          const loc = SUPPORTED_LOCALES[locKey];
          const isSelected = loc.code === locale;
          return (
            <button
              key={loc.code}
              type="button"
              onClick={() => setLocale(loc.code)}
              aria-pressed={isSelected ? 'true' : 'false'}
              className={`px-2.5 py-1.5 rounded-lg border text-sm font-medium focus:outline-none focus:ring-2 focus:ring-indigo-500 ${
                isSelected
                  ? 'border-indigo-500 bg-indigo-50 text-indigo-700'
                  : 'border-gray-300 bg-white text-gray-700 hover:bg-gray-50'
              }`}
            >
              {loc.flag} {loc.nativeName} ({loc.code.toUpperCase()})
            </button>
          );
        })}
      </div>
    </div>
  );
};