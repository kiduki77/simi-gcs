import * as React from "react";
import * as DialogPrimitive from "@radix-ui/react-dialog";
import { XIcon } from "lucide-react";

import { translate, useLanguage } from "@simi/i18n";

import { cn } from "./utils";

function Dialog({
  ...props
}: React.ComponentProps<typeof DialogPrimitive.Root>) {
  return <DialogPrimitive.Root data-slot="dialog" {...props} />;
}

function DialogTrigger({
  ...props
}: React.ComponentProps<typeof DialogPrimitive.Trigger>) {
  return <DialogPrimitive.Trigger data-slot="dialog-trigger" {...props} />;
}

function DialogPortal({
  ...props
}: React.ComponentProps<typeof DialogPrimitive.Portal>) {
  return <DialogPrimitive.Portal data-slot="dialog-portal" {...props} />;
}

function DialogClose({
  ...props
}: React.ComponentProps<typeof DialogPrimitive.Close>) {
  return <DialogPrimitive.Close data-slot="dialog-close" {...props} />;
}

/**
 * 오버레이만 forwardRef인 이유: 이 파일은 React 19용 shadcn에서 왔고 저장소는 React 18이다.
 * Radix Presence가 Slot으로 ref를 얹어서 함수 컴포넌트면 열 때마다 콘솔 경고가 쌓인다.
 */
const DialogOverlay = React.forwardRef<
  React.ElementRef<typeof DialogPrimitive.Overlay>,
  React.ComponentPropsWithoutRef<typeof DialogPrimitive.Overlay>
>(({ className, ...props }, ref) => (
  <DialogPrimitive.Overlay
    ref={ref}
    data-slot="dialog-overlay"
    className={cn(
      "data-[state=open]:animate-in data-[state=closed]:animate-out data-[state=closed]:fade-out-0 data-[state=open]:fade-in-0 fixed inset-0 z-50 bg-black/50",
      className,
    )}
    {...props}
  />
));
DialogOverlay.displayName = DialogPrimitive.Overlay.displayName;

/** 창 너비 단계. 호출부가 !important로 덮으면 같은 파일의 다른 max-w까지 이기거나 sm: 접두어 누락 시 조용히 512px로 남는다. */
const DIALOG_SIZES = {
  sm: "sm:max-w-lg", // 확인창
  md: "sm:max-w-[640px]", // 짧은 폼
  lg: "sm:max-w-[840px]", // 목록이 있는 창
  xl: "sm:max-w-[1100px]", // 2단 폼
  full: "sm:max-w-[min(1720px,94vw)]", // 표·다단 폼(넓은 화면 사용)
} as const

export type DialogSize = keyof typeof DIALOG_SIZES

/**
 * 화면을 덮지 않는 떠 있는 창. 지도 위 창(명령 콘솔 등)은 지도를 가리면 안 되므로
 * 오버레이와 가운데 정렬을 쓰지 않는다.
 */
/**
 * 두 base에 duration-200과 transition-none이 같이 붙는 이유: duration-200은 animate-in 길이용인데
 * transition-duration까지 깔고 transition-property 초기값 all이 남아 모든 속성이 느리게 바뀐다.
 */
const FLOATING_BASE =
  "bg-card text-card-foreground data-[state=open]:animate-in data-[state=closed]:animate-out data-[state=closed]:fade-out-0 data-[state=open]:fade-in-0 data-[state=closed]:zoom-out-95 data-[state=open]:zoom-in-95 fixed z-50 grid gap-4 rounded-xl border border-border shadow-xl duration-200 transition-none"

const CENTERED_BASE =
  "bg-card text-card-foreground data-[state=open]:animate-in data-[state=closed]:animate-out data-[state=closed]:fade-out-0 data-[state=open]:fade-in-0 data-[state=closed]:zoom-out-95 data-[state=open]:zoom-in-95 fixed top-[50%] left-[50%] z-50 grid w-full max-w-[calc(100%-2rem)] translate-x-[-50%] translate-y-[-50%] gap-5 rounded-xl border border-border p-6 shadow-xl duration-200 transition-none"

/**
 * 토스트 위의 클릭인지. 토스트는 창 위의 다른 층(z-60)이라 Radix에게는 바깥 클릭이다.
 * 거르지 않으면 토스트 버튼을 누를 때 보던 창이 닫혀 입력값이 사라진다. 모든 창이 같은 규칙이라 여기서 거른다.
 */
function isToastTarget(target: EventTarget | null): boolean {
  return target instanceof Element && target.closest("[data-toast-id]") !== null;
}

function DialogContent({
  className,
  children,
  size = "sm",
  floating = false,
  onPointerDownOutside,
  onInteractOutside,
  ...props
}: React.ComponentProps<typeof DialogPrimitive.Content> & {
  size?: DialogSize
  floating?: boolean
}) {
  const language = useLanguage();
  return (
    <DialogPortal data-slot="dialog-portal">
      {!floating && <DialogOverlay />}
      <DialogPrimitive.Content
        data-slot="dialog-content"
        className={cn(
          floating ? FLOATING_BASE : CENTERED_BASE,
          floating ? undefined : DIALOG_SIZES[size],
          className,
        )}
        onPointerDownOutside={(event) => {
          if (isToastTarget(event.target)) event.preventDefault();
          onPointerDownOutside?.(event);
        }}
        onInteractOutside={(event) => {
          if (isToastTarget(event.target)) event.preventDefault();
          onInteractOutside?.(event);
        }}
        {...props}
      >
        {children}
        <DialogPrimitive.Close className="ring-offset-background focus:ring-ring data-[state=open]:bg-accent data-[state=open]:text-muted-foreground absolute top-4 right-4 rounded-xs opacity-70 transition-opacity hover:opacity-100 focus:ring-2 focus:ring-offset-2 focus:outline-hidden disabled:pointer-events-none [&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4">
          <XIcon />
          <span className="sr-only">{translate(language, "common.close")}</span>
        </DialogPrimitive.Close>
      </DialogPrimitive.Content>
    </DialogPortal>
  );
}

function DialogHeader({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="dialog-header"
      className={cn("flex flex-col gap-2 text-center sm:text-left", className)}
      {...props}
    />
  );
}

function DialogFooter({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="dialog-footer"
      className={cn(
        "flex flex-col-reverse gap-2 sm:flex-row sm:justify-end",
        className,
      )}
      {...props}
    />
  );
}

function DialogTitle({
  className,
  ...props
}: React.ComponentProps<typeof DialogPrimitive.Title>) {
  return (
    <DialogPrimitive.Title
      data-slot="dialog-title"
      className={cn("text-lg leading-none font-semibold", className)}
      {...props}
    />
  );
}

function DialogDescription({
  className,
  ...props
}: React.ComponentProps<typeof DialogPrimitive.Description>) {
  return (
    <DialogPrimitive.Description
      data-slot="dialog-description"
      className={cn("text-muted-foreground text-sm", className)}
      {...props}
    />
  );
}

export {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogOverlay,
  DialogPortal,
  DialogTitle,
  DialogTrigger,
};
