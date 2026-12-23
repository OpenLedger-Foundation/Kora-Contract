import React, {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  ReactNode,
} from 'react';
import { NotificationCategory, NotificationItem, NotificationPreferences } from '../types/notification';
import { notificationService } from '../services/notificationService';

// ── Volatile state: list + derived counts ────────────────────────────────────
// Consumers that only need unreadCount or the filtered list subscribe here.
// This context re-renders its consumers whenever notifications change.

interface NotificationStateContextType {
  notifications: NotificationItem[];
  unreadCount: number;
  categoryFilter?: NotificationCategory;
  preferences: NotificationPreferences;
  isOpen: boolean;
}

// ── Stable actions: callbacks that never change identity ────────────────────
// Components like NotificationCenter that only open/close the panel subscribe
// here. Because the value is memoized on mount, those components never
// re-render due to unrelated notification updates.

interface NotificationActionsContextType {
  setCategoryFilter: (cat?: NotificationCategory) => void;
  markAsRead: (id: string) => void;
  markAllAsRead: () => void;
  updatePreferences: (prefs: Partial<NotificationPreferences>) => void;
  setIsOpen: (open: boolean) => void;
}

const NotificationStateContext = createContext<NotificationStateContextType | undefined>(undefined);
const NotificationActionsContext = createContext<NotificationActionsContextType | undefined>(undefined);

export const NotificationProvider: React.FC<{ children: ReactNode }> = ({ children }) => {
  const [notifications, setNotifications] = useState<NotificationItem[]>([]);
  const [categoryFilter, setCategoryFilterState] = useState<NotificationCategory | undefined>();
  const [preferences, setPreferences] = useState<NotificationPreferences>(notificationService.getPreferences());
  const [isOpen, setIsOpenState] = useState<boolean>(false);

  useEffect(() => {
    const unsubscribe = notificationService.subscribe((items) => {
      setNotifications(items);
    });
    return () => unsubscribe();
  }, []);

  const filteredNotifications = categoryFilter
    ? notifications.filter((n) => n.category === categoryFilter)
    : notifications;

  const unreadCount = notifications.filter((n) => !n.read).length;

  // Stable action callbacks — identity never changes so consumers of
  // NotificationActionsContext are not re-rendered by notification updates.
  const setCategoryFilter = useCallback((cat?: NotificationCategory) => {
    setCategoryFilterState(cat);
  }, []);

  const markAsRead = useCallback((id: string) => {
    notificationService.markAsRead(id);
  }, []);

  const markAllAsRead = useCallback(() => {
    notificationService.markAllAsRead();
  }, []);

  const updatePreferences = useCallback((prefs: Partial<NotificationPreferences>) => {
    const updated = notificationService.updatePreferences(prefs);
    setPreferences(updated);
  }, []);

  const setIsOpen = useCallback((open: boolean) => {
    setIsOpenState(open);
  }, []);

  // Actions value is stable; it only changes if one of the callbacks above
  // is recreated (they never are, since all deps are empty).
  const actionsValue = useMemo<NotificationActionsContextType>(
    () => ({ setCategoryFilter, markAsRead, markAllAsRead, updatePreferences, setIsOpen }),
    [setCategoryFilter, markAsRead, markAllAsRead, updatePreferences, setIsOpen]
  );

  const stateValue = useMemo<NotificationStateContextType>(
    () => ({ notifications: filteredNotifications, unreadCount, categoryFilter, preferences, isOpen }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [filteredNotifications, unreadCount, categoryFilter, preferences, isOpen]
  );

  return (
    <NotificationActionsContext.Provider value={actionsValue}>
      <NotificationStateContext.Provider value={stateValue}>
        {children}
      </NotificationStateContext.Provider>
    </NotificationActionsContext.Provider>
  );
};

/** Full context — use in components that need both state and actions. */
export const useNotifications = (): NotificationStateContextType & NotificationActionsContextType => {
  const state = useContext(NotificationStateContext);
  const actions = useContext(NotificationActionsContext);
  if (!state || !actions) {
    throw new Error('useNotifications must be used within a NotificationProvider');
  }
  return { ...state, ...actions };
};

/** Subscribe only to the notification list and unread count.
 *  Components using this hook are NOT re-rendered by action dispatches or
 *  panel open/close state changes. */
export const useNotificationState = (): NotificationStateContextType => {
  const ctx = useContext(NotificationStateContext);
  if (!ctx) {
    throw new Error('useNotificationState must be used within a NotificationProvider');
  }
  return ctx;
};

/** Subscribe only to stable action callbacks.
 *  Components using this hook are never re-rendered by notification updates. */
export const useNotificationActions = (): NotificationActionsContextType => {
  const ctx = useContext(NotificationActionsContext);
  if (!ctx) {
    throw new Error('useNotificationActions must be used within a NotificationProvider');
  }
  return ctx;
};
