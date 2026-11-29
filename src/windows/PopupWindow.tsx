import { invoke } from '@tauri-apps/api/core';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { type CSSProperties, type ReactElement, useEffect, useRef } from 'react';
import CalendarView from '../components/calendar/CalendarView.tsx';
import { WINDOW_RADIUS } from '../constants/window.ts';
import { useWindowCornerMask } from '../hooks/useWindowCornerMask.ts';
import { useConfigSync } from '../sync/configStore.ts';
import { isWindows } from '../utils/platform.ts';

const PopupWindow = (): ReactElement => {
  const readyCalled = useRef(false);
  const { data } = useConfigSync();
  const { isWindowsEffect: windowTransparency, macosEffect: windowEffect } = data;

  useEffect(() => {
    if (isWindows) {
      void getCurrentWindow().setShadow(false);
    }
  }, []);

  useEffect(() => {
    if (readyCalled.current) return;

    const appWindow = getCurrentWindow();
    let unlistenResize: (() => void) | undefined;
    let resizeObserver: ResizeObserver | null = null;
    let fallbackTimer: ReturnType<typeof setTimeout> | undefined;
    let cancelled = false;

    /** 立即通知后端就绪；成功后停止监听，失败则保留监听与兜底定时器以便重试。 */
    const fireReady = (): void => {
      if (cancelled || readyCalled.current) return;
      // 后端可能因「任务栏弹窗功能未启用」等原因拒绝；此时保持未就绪状态，
      // 下次尺寸变化或兜底定时器会重试，避免出现未处理的 Promise 拒绝。
      invoke('popup_ready')
        .then(() => {
          readyCalled.current = true;
          if (fallbackTimer !== undefined) {
            clearTimeout(fallbackTimer);
            fallbackTimer = undefined;
          }
          unlistenResize?.();
          resizeObserver?.disconnect();
        })
        .catch((error: unknown) => {
          console.warn('[popup_ready] 通知后端就绪失败，稍后重试', error);
          scheduleFallbackRetry();
        });
    };

    /** 安排一次兜底重试：极端情况下尺寸事件不再触发时仍能解锁后端挂起的展示。 */
    const scheduleFallbackRetry = (): void => {
      if (cancelled || readyCalled.current || fallbackTimer !== undefined) return;
      fallbackTimer = setTimeout(() => {
        fallbackTimer = undefined;
        fireReady();
      }, 450);
    };

    const tryFireWhenSized = async (): Promise<void> => {
      if (cancelled || readyCalled.current) return;
      try {
        const size = await appWindow.innerSize();
        if (size.width > 0 && size.height > 100) {
          fireReady();
        }
      } catch {
        // ignore
      }
    };

    void (async () => {
      try {
        unlistenResize = await appWindow.onResized(() => {
          void tryFireWhenSized();
        });
        if (cancelled) {
          unlistenResize();
        }
      } catch {
        // ignore
      }
    })();

    const root = document.getElementById('root');
    if (root) {
      resizeObserver = new ResizeObserver(() => {
        void tryFireWhenSized();
      });
      resizeObserver.observe(root);
    }

    requestAnimationFrame(() => {
      requestAnimationFrame(() => {
        void tryFireWhenSized();
      });
    });

    scheduleFallbackRetry();

    return () => {
      cancelled = true;
      if (fallbackTimer !== undefined) {
        clearTimeout(fallbackTimer);
      }
      unlistenResize?.();
      resizeObserver?.disconnect();
    };
  }, []);

  // 统一应用前端圆角遮罩
  useWindowCornerMask();

  useEffect(() => {
    invoke('set_macos_vibrancy', {
      enabled: windowTransparency,
      effect: windowEffect,
    }).catch(console.error);
  }, [windowEffect, windowTransparency]);

  return (
    <CalendarView
      transparent={isWindows ? windowTransparency : true}
      backgroundOpacity={windowTransparency ? 72 : 100}
      style={
        {
          '--calendar-radius': `${WINDOW_RADIUS}px`,
          '--calendar-shadow': 'none',
        } as CSSProperties
      }
    />
  );
};

export default PopupWindow;
